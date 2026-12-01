//! Regex-basierte Analyse von Compiler-Ausgaben: fehlende Header,
//! pkg-config-Pakete und CMake-Module.

use crate::core::distro::DistroFamily;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Mitgelieferte Start-Wissensbasis; lokale Learnings ergänzen diese.
const DEFAULT_MAPPINGS: &str = include_str!("../../assets/default_mappings.json");
/// Bibliotheken, die eine Distribution nicht mehr anbietet. Bewusst eine
/// eigene Datei: `default_mappings.json` ist eine flache Zuordnung.
const STUB_LIBRARIES: &str = include_str!("../../assets/stub_libraries.json");

/// Obergrenzen für die Lerndatei. Sie verhindern unbegrenztes Wachstum; bei
/// Überschreitung werden die am längsten nicht mehr benutzten Einträge entfernt.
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
    /// Linker-Fehler `cannot find -l<name>` (soname ohne Entwicklungsdatei).
    Library(String),
    /// Ein CMake-Finder meldet eine kaputte oder leere Version, obwohl das
    /// Paket installiert ist. Das ist kein fehlendes Paket.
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

    /// Suchbegriff für den Paketmanager: immer kleingeschrieben, da Linux-
    /// Paketnamen praktisch nie Großbuchstaben enthalten (`Boost` -> `boost`).
    /// Ursprünglicher Name aus der Compiler-Ausgabe (mit Großschreibung).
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
            MissingDep::Header(h) => h.trim_end_matches(".h").to_ascii_lowercase(),
            MissingDep::PkgConfig(p) | MissingDep::CMakeModule(p) => p
                .trim_end_matches("-config")
                .trim_end_matches("Config")
                .to_ascii_lowercase(),
            MissingDep::Tool(t) | MissingDep::Library(t) => t.to_ascii_lowercase(),
            MissingDep::FinderBroken(m) => m.to_ascii_lowercase(),
        }
    }
}

/// Ein Finder-/Versionsfehler darf eine bereits verifizierte Zuordnung nicht
/// abwerten: Das Paket ist installiert, der Find-Mechanismus des Projekts ist
/// defekt.
pub fn should_penalize_mapping(dep: &MissingDep) -> bool {
    !dep.is_finder_broken()
}

/// Generische Wissensbasis: CMake-Modul- und pkg-config-Namen auf die
/// passenden Distributionspakete abbilden. Das ist ausdrücklich *keine*
/// projekt- oder anwendungsspezifische Sonderbehandlung: Jeder Eintrag gilt
/// für alle Projekte, die diese Bibliothek verwenden. Unbekannte Namen fallen
/// auf den Namen selbst zurück und werden anschließend verifiziert.
/// Verteilt die Konfigurationstabelle `family:Modul` einmalig und
/// kleingeschrieben. Sie ist die gemeinsame Quelle; die `match`-Liste weiter
/// unten bleibt nur als Rueckfall fuer Namen, die dort noch fehlen.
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

/// Familienkuerzel aus dem Paketmanager-Namen.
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

/// Aus der Ausgabe eines Paket-Suchbefehls den ersten brauchbaren Paketnamen ziehen.
pub fn packages_from_search(output: &str, term: &str, package_manager: &str) -> Vec<String> {
    let mut packages: Vec<String> = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let name = match package_manager {
            // `apt-cache search` liefert "name - Beschreibung", `apt-file search`
            // dagegen "name: /pfad". Beide Formen muessen parsebar bleiben.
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
                    continue; // reiner Dateipfad aus pacman -Fq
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
    // Exakter Name zuerst, dann Praefix (auch lib<term>), dann Suffix.
    // Innerhalb einer Stufe bleibt die Reihenfolge der Paketmanager-Ausgabe.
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

/// Dateiname eines Build-Stubs, falls die Distribution diese Bibliothek fuer
/// diese Familie nicht mehr anbietet (`family:linker_name` -> Dateiname).
pub fn stub_library_file(family: &str, library: &str) -> Option<String> {
    let table: HashMap<String, String> = serde_json::from_str(STUB_LIBRARIES).ok()?;
    let key = format!("{}:{}", family.to_ascii_lowercase(), library);
    table.get(&key).cloned()
}

/// Erster Treffer der generischen Suche. Die vollstaendige Liste liefert
/// `packages_from_search`; mehrere Pakete koennen denselben Namensteil tragen.
#[cfg(test)]
pub fn package_from_search(output: &str, term: &str, package_manager: &str) -> Option<String> {
    packages_from_search(output, term, package_manager)
        .into_iter()
        .next()
}

/// Paketnamen aus einer `zypper`-Tabellenzeile lesen
/// (`   | libfoo-devel | Beschreibung | package`).
fn zypper_package_name(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let name = if trimmed.contains('|') {
        trimmed.split('|').nth(1)?.trim()
    } else {
        trimmed.split_whitespace().next()?
    };
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Paketnamen aus einer `dnf`-Zeile lesen. `dnf provides` liefert
/// `name-version-release.arch : Beschreibung`, `dnf search` dagegen
/// `name.arch<TAB>Beschreibung`.
fn dnf_package_name(line: &str) -> Option<String> {
    let token = line.split_whitespace().next()?.trim();
    if token.is_empty() {
        return None;
    }
    // Epoch-Präfix: `1:foo-1.0-1.x86_64` -> `foo-1.0-1.x86_64`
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
        // Version und Release abschneiden.
        name = parts[..parts.len() - 2].join("-");
    }
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// Prüft, ob ein Paketname wirklich zum Suchbegriff gehört. Reine
/// Teilstring-Treffer sind zu unscharf (`ecm` steckt auch mitten in anderen Namen).
/// Der Begriff muss am Anfang oder Ende stehen (inkl. `lib`-Präfix); Treffer
/// mitten im Namen sind zu unscharf.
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
    // Modulnamen wie `libiniparser` entsprechen Paketen wie `iniparser-devel`.
    if let Some(stripped) = term.strip_prefix("lib") {
        if stripped.len() >= 3 && (name.starts_with(stripped) || name.ends_with(stripped)) {
            return true;
        }
    }
    // Suchbegriff enthält den Paketnamen, z. B. `libpng` -> `png`.
    term.ends_with(name) && name.len() >= 3
}

/// Stabile Art-Bezeichnung einer Abhängigkeit für den Lernschlüssel.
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

/// Stabile Kennung einer Abhängigkeit innerhalb eines Builds.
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

/// Grobe Klassifikation eines fehlgeschlagenen Builds. Sie entscheidet, ob
/// weitere Paketinstallationen überhaupt helfen können.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Dependency,
    FinderBroken,
    VersionMismatch,
    Vendored,
    SourceCode,
    Packaging,
    /// Das Build-Skript hat kein Paket erzeugt (`__GIT2PKG_NO_ARTIFACT__`).
    NoArtifact,
    /// Das Paket enthaelt keine Binaries (`__GIT2PKG_EMPTY_PACKAGE__`).
    EmptyPackage,
    /// Die Toolchain der Distribution ist aelter als die MSRV des Projekts.
    Toolchain,
    Unknown,
}

impl FailureKind {
    /// Kurzer Hinweis, ob weitere Paketinstallationen ueberhaupt helfen.
    pub fn hint(self) -> &'static str {
        match self {
            FailureKind::EmptyPackage => {
                "no binaries were packaged - check the install prefix and install rules"
            }
            FailureKind::NoArtifact => "the build finished without producing a package file",
            FailureKind::Toolchain => {
                "the distribution toolchain is older than the project requires"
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
            FailureKind::Unknown => "unknown error",
        }
    }
}

/// Die MSRV des Projekts liegt ueber der rustc-Version der Distribution.
fn is_toolchain_too_old(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    if lower.contains("lock file version") && lower.contains("next-lockfile-bump") {
        return true;
    }
    lower.contains("is not supported by the following packages")
        || lower.contains("requires rustc ")
        || lower.contains("minimum supported rust version")
        || lower.contains("unsupported rust version")
}

/// Erste Zeile einer CMake-Fehlermeldung samt Kernaussage.
///
/// Wenn keine Paketinstallation mehr hilft, ist genau diese Zeile die Ursache;
/// sie gehoert in die Zusammenfassung statt eines nichtssagenden "unknown".
pub fn first_cmake_error(output: &str) -> Option<String> {
    let mut lines = output.lines().map(str::trim);
    while let Some(line) = lines.next() {
        if !line.starts_with("CMake Error") {
            continue;
        }
        let mut text = line.to_string();
        // Die naechsten nichtleeren Zeilen nennen den eigentlichen Grund.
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

pub fn classify_failure(output: &str) -> FailureKind {
    // Marker aus dem generierten Paketskript haben Vorrang: sie beschreiben
    // den Zustand exakt, waehrend Textmuster nur Indizien sind.
    if output.contains("__GIT2PKG_NO_ARTIFACT__") {
        return FailureKind::NoArtifact;
    }
    if output.contains("__GIT2PKG_EMPTY_PACKAGE__") {
        return FailureKind::EmptyPackage;
    }
    if is_toolchain_too_old(output) {
        return FailureKind::Toolchain;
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
    // Nur echte Konflikte: "checking ... is at least version ... yes" ist
    // eine erfolgreiche Configure-Pruefung und kein Versionskonflikt.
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

/// Erkennt fatale ABI-/Bundled-Finder-Konflikte, bei denen weitere
/// Paketinstallationen nicht helfen können.
pub fn detect_abi_mismatch(output: &str) -> Option<String> {
    let lower = output.to_ascii_lowercase();
    // Nur echte Konflikte: "nicht gefunden" oder eine leere Versionssonde ist
    // eine fehlende Abhaengigkeit und darf die Aufloesung nicht abbrechen.
    if lower.contains("incompatible abi") || lower.contains("abi version mismatch") {
        return Some(
            "installed library has an incompatible ABI or the project's bundled find module rejects it"
                .to_string(),
        );
    }
    None
}

/// Kurzschlüssel für die Wissensdatenbank, z. B. `arch` oder `debian`.
pub fn family_key(family: &DistroFamily) -> &'static str {
    match family {
        DistroFamily::Arch => "arch",
        DistroFamily::Debian => "debian",
        DistroFamily::Fedora => "fedora",
        DistroFamily::Suse => "suse",
        DistroFamily::Unknown => "unknown",
    }
}

/// Normalisiert eine Git-URL, damit der Profil-Hash stabil bleibt.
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

/// SHA-256 des normalisierten Repository-Namens - ohne weitere Abhängigkeit.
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

/// Anonymer, stabiler Schlüssel für ein Repository (ohne Klartextnamen).
pub fn repo_hash(url: &str) -> String {
    repo_profile_key(url)
}

/// Nur kompilierte Build-Systeme werden für unvollständige Pakete profiliert.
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

/// Erfolgreiche, generische Bauweise für ein Repo oder eine Strukturklasse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BuildRecipe {
    #[serde(default)]
    pub signature: String,
    /// Distributionsfamilie, für die die Paketnamen gelten (arch/debian/…).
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
    /// Nur vollständig verifizierte Rezepte duerfen spaeter wiederverwendet werden.
    #[serde(default)]
    pub verified: bool,
}

/// Lokale, dauerhafte Paket-Zuordnungen ("Live-Lernen" ohne KI).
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

/// Lokale, dauerhafte Paket-Zuordnungen ("Live-Lernen" ohne KI).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LearnedFile {
    #[serde(default)]
    packages: HashMap<String, String>,
    #[serde(default)]
    deps: HashMap<String, DependencyLearning>,
    #[serde(default)]
    negative_cache: Vec<String>,
    #[serde(default)]
    build_fixes: HashMap<String, String>,
    #[serde(default)]
    repo_profiles: HashMap<String, Vec<String>>,
    #[serde(default)]
    build_recipes: HashMap<String, BuildRecipe>,
    /// Unix-Zeitstempel der letzten Nutzung je Sektion (für die LRU-Eviction).
    #[serde(default)]
    last_used: HashMap<String, u64>,
}

/// Veraltete "unvollständig"-Marker aus älteren Lerndateien ignorieren.
/// Ältere Versionen haben Anzeige-Labels statt Strategie-Keys gespeichert.
fn is_obsolete_incomplete_strategy(strategy: &str) -> bool {
    matches!(
        strategy,
        "Standard"
            | "System-Bibliotheken ohne deps/-Vorbau"
            | "Direkter Build-System-Fallback"
            | "Repository-Buildskript"
    )
}

pub struct MappingStore {
    path: PathBuf,
    learned: HashMap<String, String>,
    /// Verifizierte Zuordnungen je Abhängigkeitsart (header, tool, …).
    deps: HashMap<String, DependencyLearning>,
    negative_cache: Vec<String>,
    build_fixes: HashMap<String, String>,
    repo_profiles: HashMap<String, Vec<String>>,
    build_recipes: HashMap<String, BuildRecipe>,
    last_used: HashMap<String, u64>,
    /// Profil-Keys, die dieser Prozess bewusst geleert hat. Das Merge darf sie
    /// nicht aus dem älteren Dateistand wiederherstellen.
    cleared_profiles: HashSet<String>,
    /// Ebenso für abgewertete Abhängigkeits- und Alt-Zuordnungen.
    cleared_deps: HashSet<String>,
    cleared_learned: HashSet<String>,
    defaults: HashMap<String, String>,
}

impl MappingStore {
    pub fn mappings_path() -> PathBuf {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join(".config/git2pkg/learned_mappings.json")
    }

    pub fn load() -> Self {
        Self::from_path(Self::mappings_path())
    }

    /// Loescht die gelernte Zuordnungsdatei. Rueckgabe: wurde eine Datei entfernt.
    pub fn reset() -> bool {
        Self::reset_at(&Self::mappings_path())
    }

    pub fn reset_at(path: &Path) -> bool {
        fs::remove_file(path).is_ok()
    }

    fn from_path(path: PathBuf) -> Self {
        let defaults: HashMap<String, String> =
            serde_json::from_str(DEFAULT_MAPPINGS).unwrap_or_default();
        let text = fs::read_to_string(&path).unwrap_or_default();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();

        // Neue datei mit Sektionen; alte flache Dateien werden übernommen.
        let (learned, deps, negative_cache, build_fixes, repo_profiles, build_recipes, last_used) =
            if value.get("packages").is_some()
                || value.get("build_fixes").is_some()
                || value.get("negative_cache").is_some()
                || value.get("repo_profiles").is_some()
                || value.get("build_recipes").is_some()
                || value.get("deps").is_some()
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
                let last_used = value
                    .get("last_used")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                (
                    packages, deps, negative, fixes, profiles, recipes, last_used,
                )
            } else {
                let flat =
                    serde_json::from_value::<HashMap<String, String>>(value).unwrap_or_default();
                (
                    flat,
                    HashMap::new(),
                    Vec::new(),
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
            repo_profiles,
            build_recipes,
            last_used,
            cleared_profiles: HashSet::new(),
            cleared_deps: HashSet::new(),
            cleared_learned: HashSet::new(),
            defaults,
        };
        // Alte flache Zuordnungen als unverifizierte Einträge übernehmen.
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
        // Rezepte ohne Familie stammen aus dem alten Format und dürfen keine
        // Paketnamen in fremde Distributionen tragen.
        store
            .build_recipes
            .retain(|_, recipe| !recipe.family.is_empty());
        store.save();
        store
    }

    /// Entfernt Alt-Einträge ohne Art, wenn dieselbe Zuordnung bereits mit
    /// konkretem Art-Schlüssel existiert (z. B. nach dem Formatwechsel).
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
            // Auch beim Merge mit der Datei nicht wiederbeleben.
            self.cleared_deps.insert(key.clone());
            self.deps.remove(&key);
        }
    }

    /// Persistiert den Lernstand. Die Datei wird unter einer Lock-Datei erneut
    /// gelesen, mit dem vorhandenen Stand zusammengeführt und atomar ersetzt.
    /// Dadurch gehen parallele Learnings (GUI + CLI) nicht verloren.
    fn save(&mut self) {
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _lock = FileLock::acquire(&lock_path_for(&self.path));
        self.merge_from_disk();
        self.prune();
        let file = LearnedFile {
            packages: self.learned.clone(),
            deps: self.deps.clone(),
            negative_cache: self.negative_cache.clone(),
            build_fixes: self.build_fixes.clone(),
            repo_profiles: self.repo_profiles.clone(),
            build_recipes: self.build_recipes.clone(),
            last_used: self.last_used.clone(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&file) {
            let tmp = temp_path_for(&self.path);
            if fs::write(&tmp, json).is_ok() && fs::rename(&tmp, &self.path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    /// Führt Einträge zusammen, die eine andere Instanz seit dem Laden
    /// geschrieben hat. Lokal bekannte Werte haben Vorrang.
    fn merge_from_disk(&mut self) {
        let Ok(text) = fs::read_to_string(&self.path) else {
            return;
        };
        let Ok(disk) = serde_json::from_str::<LearnedFile>(&text) else {
            return;
        };
        for (key, value) in disk.packages {
            if self.cleared_learned.contains(&key) {
                continue;
            }
            self.learned.entry(key).or_insert(value);
        }
        for package in disk.negative_cache {
            // Alte, nicht familienbezogene Einträge verwerfen: ein auf Fedora
            // unbekannter Name kann auf openSUSE der richtige sein.
            if !package.contains('|') {
                continue;
            }
            // Ein zwischenzeitlich gelerntes Mapping hebt den Negativ-Eintrag auf.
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
        for (key, list) in disk.repo_profiles {
            if self.cleared_profiles.contains(&key) {
                continue;
            }
            let entry = self.repo_profiles.entry(key).or_default();
            for strategy in list {
                if !is_obsolete_incomplete_strategy(&strategy) && !entry.contains(&strategy) {
                    entry.push(strategy);
                }
            }
        }
        for (key, recipe) in disk.build_recipes {
            // Alte Rezepte ohne Familie nicht wiederbeleben.
            if recipe.family.is_empty() {
                continue;
            }
            self.build_recipes.entry(key).or_insert(recipe);
        }
        for (key, stamp) in disk.last_used {
            let entry = self.last_used.entry(key).or_insert(0);
            *entry = (*entry).max(stamp);
        }
        for (key, entry) in disk.deps {
            if self.cleared_deps.contains(&key) || self.deps.contains_key(&key) {
                continue;
            }
            self.deps.insert(key, entry);
        }
    }

    /// Begrenzt die Lerndatei deterministisch über die Nutzungszeitpunkte.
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
        self.prune_deps();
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

    /// Erst die gelernten Einträge prüfen, dann die mitgelieferte Basis.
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

    /// Sucht die beste bekannte Zuordnung für eine Abhängigkeit.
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
        // Mitgelieferte Wissensbasis.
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
        // Alte flache Zuordnung.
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

    /// Lernt eine Zuordnung erst nach erfolgreicher Verifikation.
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
        match self.deps.get_mut(&key) {
            Some(entry) if entry.package == package => {
                // Eine erneut verifizierte Zuordnung startet wieder bei 1,
                // auch wenn sie zuvor abgewertet wurde.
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
        // Keine flache Alt-Zuordnung mehr schreiben: der Art-Schlüssel ist
        // eindeutig, und die Migration alter Einträge bleibt lesbar.
        self.negative_cache.retain(|item| item != package);
        self.save();
    }

    /// Wertet eine Zuordnung ab, die die fehlende Abhängigkeit nicht liefert.
    pub fn penalize_dependency(&mut self, family: &str, dep: &MissingDep, package: &str) {
        let key = dependency_key(family, dep);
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

    /// Lesbare Liste der gelernten Abhängigkeits-Zuordnungen.
    pub fn explained_dependencies(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .deps
            .iter()
            .map(|(key, entry)| {
                format!(
                    "{} -> {} | verified={} score={} evidence={}",
                    key, entry.package, entry.verified, entry.score, entry.evidence
                )
            })
            .collect();
        lines.sort();
        lines
    }

    /// Merkt sich Paketnamen, die in dieser Distributionsfamilie nicht
    /// installierbar waren. Der Name allein ist nicht genug: `libfoo-devel`
    /// existiert auf openSUSE, auf Fedora heißt es `foo-devel`.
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

    /// Merkt sich einen allgemeinen Build-Fix (z. B. `cstdint`, `cmake_policy`).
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

    /// Merkt sich, dass eine Strategie für dieses Repository nur ein unvollständiges
    /// Paket erzeugt hat. Der Repository-Name wird nie im Klartext gespeichert.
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

    /// Speichert eine erfolgreiche Bauweise exakt und strukturbasiert.
    pub fn record_build_recipe(&mut self, url: &str, mut recipe: BuildRecipe) {
        // Paketnamen sind distributionsspezifisch: ein Rezept gilt nur für
        // genau die Familie, für die es gelernt wurde.
        let repo_key = format!("repo:{}:{}", repo_hash(url), recipe.family);
        let signature_key = format!("sig:{}:{}", recipe.signature, recipe.family);
        recipe.verified = true;
        let changed = self.build_recipes.get(&repo_key) != Some(&recipe)
            || self.build_recipes.get(&signature_key) != Some(&recipe);
        self.build_recipes.insert(repo_key.clone(), recipe.clone());
        self.build_recipes.insert(signature_key.clone(), recipe);
        self.touch(format!("recipes:{}", repo_key));
        self.touch(format!("recipes:{}", signature_key));
        if changed {
            self.save();
        }
    }

    /// Verwirft alle Unvollständig-Marker eines Repositories. Nötig, wenn
    /// wirklich jede Strategie markiert ist: dann ist ein neuer Versuch mit
    /// dem aktuellen Stand besser als ein Abbruch ohne einen einzigen Build.
    pub fn clear_incomplete_strategies(&mut self, url: &str) {
        let key = repo_profile_key(url);
        if self.repo_profiles.remove(&key).is_some() {
            self.cleared_profiles.insert(key);
            self.save();
        }
    }

    /// Entfernt eine frueher als unvollstaendig markierte Strategie wieder.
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

    /// Merkt sich frisch gelernte Pakete pro Repository, damit sie im naechsten
    /// Anlauf bereits im initialen Setup installiert werden koennen.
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
                ..BuildRecipe::default()
            });
        recipe.packages = packages.to_vec();
        recipe.verified = verified;
        self.build_recipes.insert(key.clone(), recipe);
        self.touch(format!("recipes:{}", key));
        self.save();
    }

    /// Erst der exakte Repo-Treffer, dann die allgemeine Struktur-Signatur.
    pub fn apply_learned_recipe(
        &self,
        url: &str,
        signature: &str,
        family: &str,
    ) -> Option<(BuildRecipe, bool)> {
        let verified = |recipe: Option<&BuildRecipe>| recipe.filter(|r| r.verified).cloned();
        verified(
            self.build_recipes
                .get(&format!("repo:{}:{}", repo_hash(url), family)),
        )
        .map(|recipe| (recipe, true))
        .or_else(|| {
            verified(
                self.build_recipes
                    .get(&format!("sig:{}:{}", signature, family)),
            )
            .map(|recipe| (recipe, false))
        })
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
    path.with_extension("json.tmp")
}

/// Einfache, prozessübergreifende Sperre über eine Lock-Datei. Sie ist nur
/// best-effort: Schlägt das Sperren fehl, wird trotzdem zusammengeführt und
/// atomar geschrieben, damit kein Learning verloren geht.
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
                    if is_stale_lock(path) {
                        let _ = fs::remove_file(path);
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

/// Kandidaten der Such-Kaskade Stufe 1: kleingeschriebener Name und die
/// üblichen Dev-Paket-Suffixe der Distribution.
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
        // Kein doppeltes "lib" erzeugen, wenn der pkg-config-Name schon so
        // beginnt (libavformat -> nicht liblibavformat).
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

/// Stufe 2 und 3: gezielte Suche nach CMake-Konfigurationsdateien,
/// `.pc`-Dateien und Headern in der Paketdatenbank des Containers.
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

/// Paketmanager-Dateidatenbank nach dem Binary eines fehlenden Tools fragen.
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

/// Parst die Paketnamen aus der Ausgabe der Dateidatenbank.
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
                // Pfadzeile unter einem `pacman -F`-Treffer.
                continue;
            }
            // `extra/ffmpeg 2:9.1-1` -> Pfad/Repository abschneiden.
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

/// Paketnamen aus einer Datei-Datenbank-Ausgabe. Ein Dateitreffer ist bereits
/// exakt; der Paketname muss deshalb nicht noch einmal gegen den Suchbegriff
/// geprueft werden. `apt-file` nennt z. B. `libgstreamer1.0-dev` fuer
/// `gstreamer-1.0.pc`, obwohl die Schreibweise abweicht.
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
            "apt" => line.split(':').next().unwrap_or("").to_string(),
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

/// Dateipfade aus Paketmanager-Ausgaben erkennen (z. B. die Pfadzeile unter
/// einem `pacman -Fx`-Treffer).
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
    // Ein Werkzeug hat einen festen Pfad. Eine unverankerte Suche nach
    // `bin/<name>` findet auch `/usr/lib/llvm20/bin/<name>` und installiert
    // dann das falsche Paket; der exakte Pfad `/usr/bin/<name>` trifft nur das
    // Paket, das das Werkzeug wirklich in den PATH legt.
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
            // Projekt-eigene Meldungen wie "Could not find libfoo!" meinen oft
            // keine echte CMake-Datei, sondern die Bibliothek. Dann findet die
            // Datei-Datenbank das passende Entwicklerpaket über `libfoo.so`.
            let lower = module.to_ascii_lowercase();
            if lower.starts_with("lib") && lower.len() > 3 {
                files.push((format!("{}.so", lower), false));
            }
            // Viele Projekte bringen ihren eigenen Find<Name>.cmake mit; die
            // Distribution liefert dann nur die Bibliothek (z. B. libopenvdb.so
            // ohne OpenVDBConfig.cmake).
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
            // `-Fx` = exakte Zeichenkette, kein Regex - verhindert Fehltreffer.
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

/// Ein Paketname darf nur Buchstaben, Ziffern, `-`, `_`, `+` und `.` enthalten
/// und niemals mit einem Bindestrich beginnen. Alles andere wird verworfen,
/// bevor es an pacman/apt/dnf übergeben wird.
pub fn valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_+.".contains(c))
}

/// Erkennt transiente Netzwerkfehler (z. B. HTTP 5xx beim Dependency-Download).
/// Solche Fehler rechtfertigen einen erneuten Versuch derselben Strategie.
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

/// Erkennt, dass ein Repository-Buildskript die Linux-Distribution ablehnt.
/// Der Runner soll dann auf das generische Build-System zurueckfallen.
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

/// Erkennt Fehler, bei denen die System-`rustc` zu alt für Crate-Anforderungen ist.
///
/// Deckt beide gaengigen Formulierungen ab:
/// `rustc 1.85.1 is not supported by the following packages:` und
/// `package ... cannot be built because it requires rustc 1.89.0`.
/// Der C++-Compiler der Distribution kennt ein C++23-Feature nicht
/// (z. B. `std::ranges::to` in Ubuntu 24.04 mit GCC 13).
pub fn is_compiler_too_old(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("compiler doesn't support std::")
        || lower.contains("compiler does not support std::")
        || lower.contains("__cpp_lib_ranges_to_container - not found")
}

pub fn detect_outdated_rustc(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    // Ein zu altes Cargo versteht moderne Lockfiles nicht (Version 4 braucht
    // Cargo >= 1.78). Das ist derselbe Fall wie eine zu alte rustc.
    if lower.contains("lock file version") && lower.contains("next-lockfile-bump") {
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

/// Allgemeiner, dauerhaft lernbarer Build-Fix.
#[derive(Debug, Clone)]
pub struct BuildFix {
    pub key: String,
    pub description: String,
    pub value: String,
}

/// Erkennt wiederkehrende Compiler-/CMake-Fehler und liefert den passenden Fix.
/// Sucht in einer CMake-Fehlermeldung ein Projekt-Config-Paket, das auf eine
/// nicht existierende Datei verweist (etwa ein Windows-`.lib` in einem
/// Linux-Superbuild). Liefert das Verzeichnis `.../cmake/<Paket>`, das beim
/// naechsten Versuch verworfen werden sollte.
///
/// Bewusst eng: nur Pfade unter `/work/`, nur der CMake-Import-Fehler und nur
/// Config-Verzeichnisse. So kann kein Systempaket versehentlich getroffen werden.
pub fn staged_cmake_config_to_drop(output: &str) -> Option<String> {
    // CMake bricht lange Meldungen um ("but this file does\nnot exist").
    // Deshalb wird der Text normalisiert, bevor gesucht wird.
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

/// Sammelt CMake-Variablen, die eine Bibliotheksdatei erwarten, aus
/// Meldungen der Form `Could NOT find GLEW (missing: GLEW_LIBRARIES)`.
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

/// Wie [`missing_library_vars`], aber fuer Include-Verzeichnisse.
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
            description: "Fehlender Standard-Header <cstdint>".to_string(),
            value: "-include cstdint".to_string(),
        });
    }

    if is_cmake_policy_error(output) {
        fixes.push(BuildFix {
            key: "cmake_policy".to_string(),
            description: "CMake-Policy-/Prefix-Fehler".to_string(),
            value: "-DCMAKE_POLICY_VERSION_MINIMUM=3.5 -DCMAKE_SUPPRESS_DEVELOPER_ERRORS=ON"
                .to_string(),
        });
    }

    if is_compiler_too_old(output) {
        fixes.push(BuildFix {
            key: "newer_gxx".to_string(),
            description: "C++-Compiler der Distribution zu alt".to_string(),
            value: "install the newest available g++ and use it".to_string(),
        });
    }

    if detect_outdated_rustc(output) {
        fixes.push(BuildFix {
            key: "rustup_toolchain".to_string(),
            description: "Veraltete rustc-Toolchain der Distribution".to_string(),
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
            description: "Fehlende Git-Submodule im Quellcode".to_string(),
            value: "git submodule update --init --recursive".to_string(),
        });
    }

    fixes
}

/// Spezifischer CMake-4.x-Fehler: source_group ist kein Prefix des Dateipfads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceGroupError {
    pub file: String,
    pub line: usize,
    /// Absoluter Dateipfad aus der Fehlermeldung, falls vorhanden.
    pub hint: Option<String>,
}

/// Erkennt `CMake Error at <datei>:<zeile> (source_group): ... is not a prefix of file`.
pub fn detect_source_group_error(output: &str) -> Option<SourceGroupError> {
    // Zeilenbasiert: funktioniert mit rohem Log genauso wie mit `[err]`/`[out]`
    // präfigierten Zeilen und mit über mehrere Zeilen verteilten Meldungen.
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

/// Bekannte CMake-4.x-Policy-Fehler inkl. verschachtelter ExternalProjects.
pub fn is_cmake_policy_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    (lower.contains("source_group") && lower.contains("is not a prefix of file"))
        || (lower.contains("compatibility with cmake <")
            && (lower.contains("3.5") || lower.contains("3.10")))
}

/// Liest `option(<NAME> "<doc>" <DEFAULT>)` aus CMake-Dateien und liefert
/// die passenden `-D`-Flags fuer system-nahe bzw. geteilte Bibliotheken.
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

/// Parst generische CMake-Hinweise wie `or pass -DFOO_BAR=ON`.
pub fn cmake_alternative_flags(output: &str) -> Vec<String> {
    let Ok(regex) = Regex::new(r"(?:or\s+)?(?:pass|set)\s+(-D[A-Za-z0-9_]+=[A-Za-z0-9_./-]+)")
    else {
        return Vec::new();
    };
    let mut flags: Vec<String> = Vec::new();
    for found in regex.captures_iter(output) {
        // Satzzeichen aus Fließtext gehören nicht zum Flag-Wert.
        let flag = found[1].trim_end_matches(['.', ',', ';', ':']).to_string();
        if !flag.ends_with('=') && !flags.contains(&flag) {
            flags.push(flag);
        }
    }
    flags
}

/// Der Linker nennt bei `DSO missing from command line` die Bibliothek, die in
/// der Link-Zeile fehlt. Der Name ist eindeutig und darf als Linker-Flag
/// nachgereicht werden.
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

/// Die letzte Zeile, die einen echten Buildfehler beschreibt. Fuer die
/// Endmeldung ist sie aussagekraeftiger als der zuletzt vermutete Paketname.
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

/// Allgemeine Wörter sind keine Kommandozeilen-Werkzeuge.
fn is_generic_tool_word(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "tool"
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
            // Häufige englische Füllwörter aus Statusmeldungen
            // (z. B. "libraries were not found").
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

/// Ein CMake-Finder hat eine kaputte oder leere Version geparst.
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
    // Kaputte Finder liefern Folgen wie ".", ".." oder "...".
    if version.chars().all(|c| matches!(c, '.' | ',' | '?' | '!')) {
        return true;
    }
    !version
        .chars()
        .next()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false)
}

/// Erkennt Meldungen wie
/// `ExampleModule version .. found ..., but at least version 3.3 is required`.
/// Das Paket ist dabei installiert; der Finder des Projekts parst nur die
/// Version falsch. Solche Fälle dürfen nicht als fehlendes Paket gelten.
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

/// Kompiliert jedes Muster nur einmal. Die Muster sind fest, der Cache waechst
/// also nicht - ohne ihn entstanden bei jedem Analyseaufruf rund 25 neue Regexe.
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

pub fn analyze_output(output: &str) -> Vec<MissingDep> {
    let header_re = compiled_regex(r"fatal error:\s*([^\s:]+):\s*No such file or directory");
    let pkg_re = compiled_regex(r"No package '([^']+)' found");
    // CMake's FindPkgConfig: "None of the required 'fftw3' found".
    let pkg_required_re = compiled_regex(r"None of the required '([^']+)' found");
    // Eigene Meldungen der Projekte: "Neither webkit2gtk-4.1 nor webkit2gtk-4.0
    // was found." Genannt werden dort pkg-config-Namen; ein Paket heisst auf
    // vielen Distributionen genauso.
    let pkg_name_token_re = compiled_regex(r"[A-Za-z][A-Za-z0-9+_.]*-[0-9]+(?:\.[0-9]+)*");
    let pkg2_re = compiled_regex(r"Package '([^']+)'[^\n]*not found");
    let cmake_find_re = compiled_regex(r"(?i)Could\s+NOT\s+find\s+([A-Za-z0-9_+\-]+)");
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
    let tool_quoted_re =
        compiled_regex(r#"(?i)(?:tool|executable|program)\s+['\"]([A-Za-z0-9_+.\-]+)['\"]"#);
    // CMake: "Example-Tool requested but executable not found".
    let requested_tool_re =
        compiled_regex(r"(?i)\b([A-Za-z0-9_+\-]+)\s+requested\s+but\s+executable\s+not\s+found");
    // CMake-Module melden fehlende Datenpakete z. B. als
    // "Missing wayland-protocols pkgdatadir".
    let pkgdata_re = compiled_regex(r"(?i)missing\s+([A-Za-z0-9_+.\-]+)\s+pkgdatadir");
    // Linker: `/usr/bin/ld: cannot find -lssl` bzw. `-l:libssl.so`. Das Paket
    // liefert die Bibliothek, aber (noch) nicht die `.so`-Entwicklungsdatei.
    let library_re = compiled_regex(r"cannot find -l:?([A-Za-z0-9_+.\-]+)");
    // Autoconf-Projekte melden fehlende Bibliotheken als
    // "configure: error: cannot find required curses/ncurses library".
    let required_library_re = compiled_regex(
        r"(?i)cannot find (?:the )?required\s+([A-Za-z0-9_+.\-]+(?:/[A-Za-z0-9_+.\-]+)*)\s+library",
    );
    // CMake-Fehlerblöcke nennen das Modul oft nur im Dateinamen des Finders
    // oder in der Meldung "Unable to find requested <Name> installation".
    let find_module_re = compiled_regex(r"(?i)Find([A-Za-z0-9_+\-]+)\.cmake");
    let requested_cmake_re =
        compiled_regex(r"(?i)Unable to find requested\s+([A-Za-z0-9_+\-]+)\s+installation");
    let find_package_call_re = compiled_regex(r"(?i)find_package\s*\(\s*([A-Za-z0-9_+\-]+)");
    let cmake_program_names_re =
        compiled_regex(r"(?i)using the following names:\s*([A-Za-z0-9_+.\-]+)");
    let cmake_missing_header_re = compiled_regex(r#"(?i)Cannot find .*?header file\s+'([^']+)'"#);
    let cmake_missing_library_re = compiled_regex(r#"(?i)Cannot find .*?library\s+'([^']+)'"#);
    // Meson: `Dependency "libavformat" not found (tried pkg-config and cmake)`
    // sowie `Run-time dependency libavformat found: NO`.
    let meson_dep_re = compiled_regex(r#"(?i)dependency\s+"?([A-Za-z0-9_+.\-]+)"?\s+not found"#);
    let meson_found_no_re = compiled_regex(
        r"(?i)(?:run-time|build-time)?\s*dependency\s+([A-Za-z0-9_+.\-]+)\s+found:\s*NO",
    );
    let meson_program_re = compiled_regex(r"(?i)program\s+'([^']+)'\s+found:\s*NO");
    // Bundled Find-Module: "Neither Imath (OpenEXR v3) nor IlmBase ... can be found!"
    let neither_re = compiled_regex(r"(?i)neither\s+([A-Za-z0-9_+\-]+)\s+.*can be found");

    let mut deps: Vec<MissingDep> = Vec::new();
    let mut in_cmake_error = false;
    let mut cmake_block_has_module = false;

    for line in output.lines() {
        let trimmed = line.trim();
        // Erfolgsmeldungen wie `-- Found EXPAT: ... (found version "2.10.0")`
        // sind keine Fehler und dürfen nie in den Resolver gelangen.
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
        // Reine Statusmeldungen wie `-- XYZ NOT found, using bundled version...`
        // sind keine fehlenden System-Dependencies.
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
        for caps in pkg_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::PkgConfig(caps[1].to_string()));
        }
        for caps in pkg_required_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::PkgConfig(caps[1].to_string()));
        }
        // "Neither webkit2gtk-4.1 nor webkit2gtk-4.0 was found." - die
        // Verneinung steht am Satzanfang, nicht vor "found".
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
        for caps in meson_dep_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::PkgConfig(caps[1].to_string()));
        }
        for caps in meson_found_no_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::PkgConfig(caps[1].to_string()));
        }
        for caps in meson_program_re.captures_iter(trimmed) {
            let name = &caps[1];
            if !is_generic_tool_word(name) {
                push_unique(&mut deps, MissingDep::Tool(name.to_string()));
            }
        }
        for caps in neither_re.captures_iter(trimmed) {
            let name = &caps[1];
            if !is_generic_tool_word(name) {
                push_unique(&mut deps, MissingDep::CMakeModule(name.to_string()));
            }
        }
        for caps in cmake_find_re.captures_iter(trimmed) {
            let name = &caps[1];
            // `Could not find a package configuration file ...` liefert `a`.
            if name.eq_ignore_ascii_case("a") {
                continue;
            }
            push_unique(&mut deps, MissingDep::CMakeModule(name.to_string()));
        }
        for caps in cmake_config_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::CMakeModule(caps[1].to_string()));
        }
        if in_cmake_error {
            let mut found_module = false;
            // Ein Pfad unter /usr/share/cmake/... ist ein Modul von CMake
            // selbst (z. B. FindPackageHandleStandardArgs.cmake in einer
            // Fehlerzeile) - daraus folgt keine fehlende Abhaengigkeit.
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
        // Auch in einem CMake-Fehlerblock ist ein fehlendes Programm ein Tool.
        for caps in requested_tool_re.captures_iter(trimmed) {
            let name = &caps[1];
            if !is_generic_tool_word(name) {
                push_unique(&mut deps, MissingDep::Tool(name.to_string()));
            }
        }
        // Explizite Shell-Fehler bleiben auch in CMake-Blöcken Tool-Fehler.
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
        for caps in pkgdata_re.captures_iter(trimmed) {
            push_unique(&mut deps, MissingDep::PkgConfig(caps[1].to_string()));
        }
        for caps in required_library_re.captures_iter(trimmed) {
            let alternatives = &caps[1];
            // Bei "curses/ncurses" ist der spezifischere Name gemeint.
            let name = alternatives.rsplit('/').next().unwrap_or(alternatives);
            if name.is_empty() || name.len() > 64 || is_generic_tool_word(name) {
                continue;
            }
            push_unique(&mut deps, MissingDep::Library(name.to_string()));
        }
        if !lower.contains("-- found ") {
            for caps in library_re.captures_iter(trimmed) {
                let name = caps[1].trim_start_matches("lib").trim_end_matches(".so");
                if name.is_empty() || name.len() > 64 {
                    continue;
                }
                // Reine Zahlen (z. B. `-l1`) sind keine Bibliotheksnamen.
                if name.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                push_unique(&mut deps, MissingDep::Library(name.to_string()));
            }
        }
    }

    // Finder-/Versionsfehler ersetzen das zugehörige CMake-Modul: Es fehlt
    // kein Paket, sondern der Finder des Projekts muss den Config-Modus nutzen.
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

    // Tool-Meldungen, die nur ein bereits erkanntes CMake-/pkg-config-Modul
    // wiederholen (`webkit` neben `WEBKIT`), sind redundant.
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

    #[test]
    fn erkennt_fehlende_bibliothek_und_findpkgconfig() {
        let out = "/usr/bin/ld: cannot find -lssl: No such file or directory\ncollect2: error: ld returned 1 exit status\n";
        assert_eq!(analyze_output(out), vec![MissingDep::Library("ssl".into())]);
        assert_eq!(
            analyze_output("CMake Error: None of the required 'fftw3' found\n"),
            vec![MissingDep::PkgConfig("fftw3".into())]
        );
    }

    #[test]
    fn abhaengigkeits_id_trennt_die_art() {
        let header = MissingDep::Header("ssl.h".into());
        let library = MissingDep::Library("ssl".into());
        assert_eq!(dependency_id(&header), "header|ssl.h");
        assert_eq!(dependency_id(&library), "soname|ssl");
        assert_ne!(dependency_id(&header), dependency_id(&library));
    }

    #[test]
    fn zypper_tabelle_liefert_echte_paketnamen() {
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
    fn generische_suche_probiert_alle_zypper_kandidaten() {
        // Gleiches Tabellenformat wie zypper, neutrale Paketnamen.
        let table = "S | Name | Summary | Type\n--+--+--+--\n  | example-tool | First candidate | package\n  | example-tool-extra | Second candidate | package\n";
        assert_eq!(
            packages_from_search(table, "example-tool", "zypper"),
            vec!["example-tool".to_string(), "example-tool-extra".to_string()]
        );
    }

    #[test]
    fn generische_suche_sortiert_den_exakten_namen_zuerst() {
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
    fn autoconf_meldet_fehlende_bibliothek() {
        let out = "checking for keypad in -lncursesw6... no\nconfigure: error: cannot find required curses/ncurses library\n";
        assert!(
            analyze_output(out)
                .iter()
                .any(|dep| matches!(dep, MissingDep::Library(name) if name == "ncurses")),
            "{:?}",
            analyze_output(out)
        );
        assert_ne!(classify_failure(out), FailureKind::VersionMismatch);
        // Eine erfolgreiche Pruefung ist kein Versionskonflikt.
        assert_ne!(
            classify_failure("checking pkg-config is at least version 0.9.0... yes\n"),
            FailureKind::VersionMismatch
        );
    }

    #[test]
    fn stub_tabelle_ist_familienabhaengig() {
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
    fn apt_suche_und_dateidatenbank_liefern_paketnamen() {
        // apt-cache search: "name - Beschreibung".
        let cache = "example-tool - an example tool\nlibexample-dev - development files\n";
        assert_eq!(
            packages_from_search(cache, "example", "apt"),
            vec!["example-tool".to_string(), "libexample-dev".to_string()]
        );
        // apt-file search: "name: /pfad".
        let file = "example-tool: /usr/bin/example-tool\n";
        assert_eq!(
            packages_from_search(file, "example", "apt"),
            vec!["example-tool".to_string()]
        );
    }

    #[test]
    fn angefordertes_programm_wird_als_tool_erkannt() {
        let deps = analyze_output("Example-Tool requested but executable not found\n");
        assert!(deps.iter().any(
            |dep| matches!(dep, MissingDep::Tool(name) if name.eq_ignore_ascii_case("example-tool"))
        ), "{deps:?}");
    }

    #[test]
    fn dnf_ausgaben_liefern_echte_paketnamen() {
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
    fn lib_modul_probe_sucht_die_bibliothek() {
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
        // Auch normale Modulnamen bekommen eine Bibliothekssonde als letzte
        // Moeglichkeit: Projekte mit eigenem Find-Modul liefern oft nur die
        // Bibliothek (OpenVDB hat z. B. keine Config-Datei).
        let zlib = probe_commands("pacman", &MissingDep::CMakeModule("ZLIB".to_string()));
        assert!(
            zlib.iter().any(|command| command.contains("libzlib.so")),
            "{zlib:?}"
        );
        // Config-Dateien bleiben die erste Wahl.
        assert!(zlib[0].contains("ZLIBConfig.cmake"), "{zlib:?}");
    }

    #[test]
    fn nur_echte_abi_konflikte_stoppen_den_build() {
        // Ein Projekt, das die Bibliothek nicht findet (eigene Find-Module),
        // ist eine fehlende Abhaengigkeit - kein ABI-Konflikt. Sonst bricht der
        // Build ab, bevor der Resolver das Paket installieren kann.
        let bundled = "CMake Error at CMakeLists.txt:694 (message):\n  ExampleModule could not be found with the bundled find module.\n";
        assert!(detect_abi_mismatch(bundled).is_none());
        assert_ne!(classify_failure(bundled), FailureKind::VersionMismatch);

        let probe =
            "Unable to determine ExampleModule ABI version from ExampleModule installation.";
        assert!(detect_abi_mismatch(probe).is_none());

        // Explizite Konflikte bleiben Konflikte.
        assert!(detect_abi_mismatch("error: incompatible ABI detected").is_some());
        assert!(detect_abi_mismatch("libfoo: ABI version mismatch").is_some());
    }

    #[test]
    fn kaputte_version_wird_als_finder_broken_klassifiziert() {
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
    fn gueltige_alte_version_bleibt_cmake_modul() {
        let out = "-- ExampleModule version 3.2.1 found in /usr/include/example, but at least version 3.3 is required\n-- Could NOT find ExampleModule (missing: EXAMPLEMODULE_VERSION_OK)\n";
        assert!(detect_finder_issues(out).is_empty());
        assert!(analyze_output(out).contains(&MissingDep::CMakeModule("ExampleModule".into())));
        assert_eq!(classify_failure(out), FailureKind::Dependency);
    }

    #[test]
    fn cmake_find_program_bleibt_tool() {
        let out = "CMake Error at CMakeLists.txt:5 (find_program):\n  Could not find SAMPLE_TOOL using the following names: sample-tool\n\n-- Configuring incomplete, errors occurred!\n";
        let deps = analyze_output(out);
        assert!(deps.contains(&MissingDep::Tool("sample-tool".into())));
    }

    #[test]
    fn cmake_find_package_fehler_ist_kein_tool() {
        let out = "CMake Error at cmake/modules/FindExampleModule.cmake:12 (message):\n  Unable to find requested ExampleModule installation: Cannot find ExampleModule library\n  'examplemodule'.  Cannot find ExampleModule header file 'examplemodule.hpp'.  ExampleModule not found in\n  system directories.\n\n-- Configuring incomplete, errors occurred!\n";
        let deps = analyze_output(out);
        assert!(deps.contains(&MissingDep::CMakeModule("ExampleModule".into())));
        assert!(!deps.iter().any(
            |dep| matches!(dep, MissingDep::Tool(name) if name.eq_ignore_ascii_case("ExampleModule"))
        ));
    }

    #[test]
    fn finder_fehler_wertet_verifiziertes_mapping_nicht_ab() {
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
    fn erkennt_fehlenden_header() {
        let out = "src/main.c:3:10: fatal error: openssl/sha.h: No such file or directory\ncompilation terminated.\n";
        assert_eq!(
            analyze_output(out),
            vec![MissingDep::Header("openssl/sha.h".into())]
        );
    }

    #[test]
    fn dokumentationshinweise_erzeugen_keine_tools() {
        let out = "*  Python dependencies for building docs not found. *\n";
        assert!(!analyze_output(out)
            .iter()
            .any(|dep| matches!(dep, MissingDep::Tool(name) if name == "documentation")));
    }

    #[test]
    fn statusmeldungen_erzeugen_keine_falschen_tools() {
        let out =
            "-- Some or all of the gtk libraries were not found. (missing: GTK2_GTK_LIBRARY)\n";
        assert!(!analyze_output(out)
            .iter()
            .any(|dep| matches!(dep, MissingDep::Tool(name) if name == "were")));
    }

    #[test]
    fn erkennt_fehlendes_pkgdatadir() {
        let out = "CMake Error at CMake/modules/FindWaylandProtocols.cmake:9 (message):\n  Missing wayland-protocols pkgdatadir\n";
        assert!(analyze_output(out)
            .iter()
            .any(|dep| matches!(dep, MissingDep::PkgConfig(name) if name == "wayland-protocols")));
    }

    #[test]
    fn erkennt_pkgconfig_fehler() {
        let out = "Package 'libcurl', required by 'virtual:world', not found\n";
        assert_eq!(
            analyze_output(out),
            vec![MissingDep::PkgConfig("libcurl".into())]
        );
    }

    #[test]
    fn erkennt_cmake_modul() {
        let out = "CMake Error: Could NOT find ZLIB (missing: ZLIB_LIBRARY)\n";
        assert!(analyze_output(out)
            .iter()
            .any(|d| matches!(d, MissingDep::CMakeModule(m) if m == "ZLIB")));
    }

    #[test]
    fn suchbegriffe_sind_kleingeschrieben() {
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
    fn konfigurationstabelle_ist_die_gemeinsame_quelle() {
        // Die JSON-Tabelle gilt fuer alle Familien; die eingebaute Liste ist
        // nur Rueckfall. Ein Eintrag muss also ohne Fallback gefunden werden.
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
    fn cmake_module_werden_auf_distro_pakte_abgebildet() {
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
    fn suchbefehle_nutzen_kleinbuchstaben() {
        let dep = MissingDep::CMakeModule("Boost".into());
        let pacman = search_command("pacman", &dep);
        assert!(pacman.contains("pacman -Ssq '^boost$'"), "{}", pacman);
        assert!(!pacman.contains("Boost"));
        assert!(search_command("apt", &dep).contains("apt-cache search 'boost'"));
        assert!(search_command("zypper", &dep).contains("zypper search 'boost'"));
    }

    #[test]
    fn paketname_aus_suchergebnis_wird_gezogen() {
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
    fn unscharfe_teilstring_treffer_werden_abgelehnt() {
        // "ecm" steckt zufaellig mitten in einem anderen Paketnamen.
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
    fn transiente_netzwerkfehler_werden_erkannt() {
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
    fn tools_wiederholen_keine_erkannten_module() {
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
    fn dateidatenbank_ignoriert_pfadzeilen_und_erkennt_repo_pakete() {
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
    fn standard_wissensbasis_enthlt_klassiker() {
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
    fn erkennt_source_group_konflikt() {
        let log = concat!(
            "[err] CMake Error at libs/locale/CMakeLists.txt:231 (source_group):\n",
            "[out]   source_group\n",
            "[out]   \"/work/deps-build/dep_example/libs/locale/include/example/locale\"\n",
            "[out]   is not a prefix of file\n",
            "[out]   \"/work/deps-build/dep_example/libs/locale/include/example/locale.hpp\"\n"
        );
        let error = detect_source_group_error(log).expect("source_group Fehler");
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
        let raw_error = detect_source_group_error(raw).expect("roher Block");
        assert_eq!(raw_error.file, "libs/locale/CMakeLists.txt");
        assert_eq!(raw_error.line, 231);
        assert!(detect_source_group_error("Could NOT find PNG").is_none());
    }

    #[test]
    fn erste_cmake_fehlerzeile_wird_zusammengefasst() {
        let text = "irgendwas\nCMake Error at /work/src/CMakeLists.txt:544 (message):\n  Could NOT find OpenSSL\nCall Stack (most recent call first):\n  x";
        let line = first_cmake_error(text).unwrap();
        assert!(line.contains("CMake Error at"));
        assert!(line.contains("Could NOT find OpenSSL"));
        assert!(!line.contains("Call Stack"));
        assert_eq!(first_cmake_error("all good"), None);
    }

    #[test]
    fn fehlende_bibliotheksvariablen_werden_erkannt() {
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
    fn fehlende_include_variablen_werden_erkannt() {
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
    fn erkennt_config_aus_echter_zeile() {
        let line = "[failure] CMake configure error: CMake Error at /work/deps-build/destdir/usr/local/lib/cmake/openssl/openssl-targets.cmake:84 (message): The imported target \"OpenSSL::SSL\" references the file \"/work/deps-build/destdir/usr/local/lib/libssl.lib\" but this file does not exist.  Possible reasons include:";
        assert_eq!(
            staged_cmake_config_to_drop(line).as_deref(),
            Some("/work/deps-build/destdir/usr/local/lib/cmake/openssl")
        );
    }

    #[test]
    fn unbrauchbares_projekt_config_wird_erkannt() {
        let text = r#"CMake Error at /work/deps-build/destdir/usr/local/lib/cmake/openssl/openssl-targets.cmake:84 (message):
  The imported target "OpenSSL::SSL" references the file
     "/work/deps-build/destdir/usr/local/lib/libssl.lib"
  but this file does not exist."#;
        assert_eq!(
            staged_cmake_config_to_drop(text).as_deref(),
            Some("/work/deps-build/destdir/usr/local/lib/cmake/openssl")
        );
        // Systempfade und andere Fehler bleiben unangetastet.
        assert_eq!(
            staged_cmake_config_to_drop(
                "/usr/lib/cmake/Foo/Foo.cmake:1
but this file does not exist"
            ),
            None
        );
        assert_eq!(staged_cmake_config_to_drop("all good"), None);
        // Der Projektquelltext ist kein Staging und wird nie entfernt.
        assert_eq!(
            staged_cmake_config_to_drop(
                "CMake Error at /work/src/cmake/modules/FindFoo.cmake:12 (message):\n  but this file does not exist"
            ),
            None
        );
        // Umgebrochene Meldung (CMake bricht bei 80 Spalten um).
        let wrapped = "CMake Error at /work/build/lib/cmake/Thing/ThingConfig.cmake:4\n  The imported target references the file but this file does\n  not exist.";
        assert_eq!(
            staged_cmake_config_to_drop(wrapped).as_deref(),
            Some("/work/build/lib/cmake/Thing")
        );
    }

    #[test]
    fn pkg_config_namen_aus_projektmeldungen() {
        let deps = analyze_output(
            "CMake Error at src/slic3r/CMakeLists.txt:992 (message):\n  Neither webkit2gtk-4.1 nor webkit2gtk-4.0 was found.\n",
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
    fn erkennt_allgemeine_build_fixes() {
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
    fn erkennt_veraltete_rustc_toolchain() {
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

        assert!(!detect_outdated_rustc(
            "error: could not compile some_crate"
        ));
        assert!(!detect_outdated_rustc("warning: rustc version is fine"));
    }

    #[test]
    fn mapping_store_lernt_und_speichert() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("git2pkg-map-{}-{}.json", std::process::id(), nanos));
        let mut store = MappingStore::from_path(path.clone());
        assert!(path.exists(), "Datei muss automatisch angelegt werden");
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
    fn kaskade_baut_kandidaten_und_suchbefehle() {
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
    fn cmake_policy_fehler_werden_erkannt() {
        assert!(is_cmake_policy_error(
            "CMake Error at libs/locale/CMakeLists.txt:231 (source_group): source_group \"x\" is not a prefix of file \"y\""
        ));
        assert!(is_cmake_policy_error(
            "Compatibility with CMake < 3.10 will be removed"
        ));
        assert!(!is_cmake_policy_error("Could NOT find PNG"));
    }

    #[test]
    fn configure_tool_fehler_werden_erkannt() {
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
    fn dso_fehler_nennt_die_fehlende_bibliothek() {
        let output = "libwx_gtk3u_core-3.1.a(utilsx11.cpp.o): undefined reference to symbol 'XGetWindowAttributes'\n/lib/x86_64-linux-gnu/libX11.so.6: error adding symbols: DSO missing from command line\n";
        assert_eq!(dso_missing_libraries(output), vec!["X11".to_string()]);
        assert!(last_build_error(output)
            .unwrap_or_default()
            .contains("DSO missing"));
    }

    #[test]
    fn positive_found_zeilen_werden_nicht_als_fehler_geparst() {
        let out = "-- Found EXPAT: /usr/lib/libexpat.so (found version \"2.10.0\")\n-- Found ZLIB: /usr/lib/libz.so (found version \"1.3.1\")\n";
        assert!(analyze_output(out).is_empty());
    }

    #[test]
    fn alle_cmake_fehler_eines_laufs_werden_erfasst() {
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
    fn ungueltige_paketnamen_werden_abgelehnt() {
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
    fn duplicate_werden_entfernt() {
        let out = "No package 'ssl' found\nNo package 'ssl' found\n";
        assert_eq!(analyze_output(out).len(), 1);
    }
    #[test]
    fn sha256_ist_korrekt() {
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn rezepte_gelten_nur_fuer_ihre_distributionsfamilie() {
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
            .apply_learned_recipe("example-app", "cmake", "arch")
            .is_some());
        // Debian darf keine Arch-Paketnamen wiederverwenden.
        assert!(store
            .apply_learned_recipe("example-app", "cmake", "debian")
            .is_none());
        assert!(store
            .apply_learned_recipe("other-app", "cmake", "debian")
            .is_none());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn build_recipes_werden_gelernt_und_wiedergefunden() {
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
            .apply_learned_recipe("example-app", "cmake+deps_dir+repo_script", "arch")
            .unwrap();
        assert!(is_exact);
        assert!(exact.skip_deps);
        let (similar, by_signature) = reloaded
            .apply_learned_recipe("sample-tool", "cmake+deps_dir+repo_script", "arch")
            .unwrap();
        assert!(!by_signature);
        assert_eq!(similar.strategy, "SystemLibsOnly");
        assert_eq!(reloaded.build_recipe_count(), 1);
        assert!(reloaded.learned_rule_count() >= 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn repo_profiles_werden_gelernt_und_uebersprungen() {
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
    fn distro_ablehnung_von_repo_skripten_wird_erkannt() {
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
    fn gelernte_repo_pakete_werden_sofort_wiedergefunden() {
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
            .apply_learned_recipe("example-app", "cmake", "arch")
            .unwrap();
        assert!(exact);
        assert_eq!(recipe.signature, "cmake");
        assert_eq!(recipe.packages, packages);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cmake_findmodule_mappings_sind_vollstaendig() {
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
                    "{module} fehlt für {manager}"
                );
            }
        }
        assert_eq!(
            distro_package_name("Boost", "apt"),
            Some("libboost-all-dev")
        );
    }

    #[test]
    fn veraltete_unvollstaendige_profile_werden_verworfen() {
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
        let store = MappingStore::from_path(path.clone());
        let list = store.repo_profiles.get("repo:abc").unwrap();
        assert!(list.is_empty(), "veraltete Labels muessen verworfen werden");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cmake_alternativ_flags_werden_aus_fehlermeldung_extrahiert() {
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
        // Satzpunkt am Satzende gehört nicht zum Flag.
        assert_eq!(
            cmake_alternative_flags("Alternatively pass -DFOO=ON."),
            vec!["-DFOO=ON".to_string()]
        );
        assert!(cmake_alternative_flags("no hint here").is_empty());
    }

    #[test]
    fn cmake_status_mit_using_bundled_ist_keine_fehlende_dependency() {
        let output = "-- IGL NOT found, using bundled version from third_party\n-- Optional plugin NOT found, using internal copy\n";
        assert!(analyze_output(output).is_empty());
        assert!(is_cmake_policy_error(
            "Compatibility with CMake < 3.5 has been removed."
        ));
        assert!(!is_cmake_policy_error("Could NOT find PNG"));
    }

    #[test]
    fn bauweise_nur_nach_verifiziertem_erfolg_gespeichert() {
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

        // Ein Programmeintrag allein ist kein verifiziertes Rezept.
        let unverified = MappingStore::from_path(path.clone());
        assert!(unverified
            .apply_learned_recipe("example-app", "cmake-signature", "arch")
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
        // Ein spaeterer Paket-Eintrag darf die Verifizierung nicht zuruecknehmen.
        store.record_repo_packages("example-app", "cmake-signature", "arch", &packages);
        let reloaded = MappingStore::from_path(path);
        let (recipe, exact) = reloaded
            .apply_learned_recipe("example-app", "cmake-signature", "arch")
            .unwrap();
        assert!(exact);
        assert!(recipe.verified);
        assert_eq!(recipe.packages, packages);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cmake_option_flags_werden_generisch_erkannt() {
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
    fn pacman_dateidatenbank_paketname_wird_geparst() {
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
    fn reset_entfernt_lerndatei() {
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
        assert!(MappingStore::reset_at(&path));
        assert!(!path.exists());
        assert!(!MappingStore::reset_at(&path));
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
    fn pacman_dateidatenbank_parst_versionen_mit_doppelpunkt() {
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
    fn dateidatenbank_treffer_werden_nicht_am_namen_gefiltert() {
        // apt-file nennt `libgstreamer1.0-dev`, obwohl der Suchbegriff
        // `gstreamer-1.0` anders geschrieben ist. Der Dateitreffer ist exakt.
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
    fn keine_doppelten_lib_paketnamen() {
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
    fn zu_alter_cpp_compiler_wird_erkannt() {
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
    fn weder_noch_meldung_wird_zur_abhaengigkeit() {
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
    fn cmake_eigene_module_werden_ignoriert() {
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
    fn bundled_find_modul_ist_kein_abi_konflikt() {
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
        // Echte Konflikte bleiben Konflikte.
        assert!(detect_abi_mismatch("error: incompatible ABI detected").is_some());
    }

    #[test]
    fn cmake_modul_sucht_auch_die_bibliotheksdatei() {
        let probes = probe_commands("pacman", &MissingDep::CMakeModule("OpenVDB".to_string()));
        assert!(
            probes.iter().any(|cmd| cmd.contains("libopenvdb.so")),
            "{probes:?}"
        );
    }

    #[test]
    fn altes_cargo_wegen_lockfile_wird_erkannt() {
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
    fn erkennt_meson_abhaengigkeiten() {
        let deps = analyze_output(
            "Run-time dependency libavformat found: NO  (tried pkg-config and cmake)\n\
             app/meson.build:146:4: ERROR: Dependency \"libavformat\" not found (tried pkg-config and cmake)",
        );
        assert!(
            deps.iter()
                .any(|dep| matches!(dep, MissingDep::PkgConfig(name) if name == "libavformat")),
            "{deps:?}"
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
    fn klassifiziert_paketmarker_und_msrv() {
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
        // Textmuster duerfen die Marker nicht ueberstimmen.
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
    fn klassifiziert_fehler_richtig() {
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
        assert_eq!(classify_failure("something odd"), FailureKind::Unknown);
    }

    #[test]
    fn abhaengigkeiten_lernen_mit_evidenz_und_score() {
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

        // Derselbe Paketname stärkt die Zuordnung.
        store.learn_dependency(
            "arch",
            &dep,
            "example-package",
            true,
            "ExampleModuleConfig.cmake",
        );
        assert_eq!(store.lookup_dependency("arch", &dep).unwrap().score, 2);

        // Drei Fehlschläge entfernen die Zuordnung wieder.
        for _ in 0..3 {
            store.penalize_dependency("arch", &dep, "example-package");
        }
        assert!(store.lookup_dependency("arch", &dep).is_none());

        // Andere Art = eigener Schlüssel.
        let tool = MissingDep::Tool("example-tool".into());
        assert!(store.lookup_dependency("arch", &tool).is_none());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn gelernte_abhaengigkeiten_ueberleben_neustart() {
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
        // Andere Distributionsfamilie = eigener Schlüssel.
        assert!(store.lookup_dependency("arch", &dep).is_none());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn parallele_stores_verlieren_keine_learnings() {
        let path = temp_mapping_path("merge");
        let mut first = MappingStore::from_path(path.clone());
        let mut second = MappingStore::from_path(path.clone());

        first.learn("arch", "Alpha", "alpha-pkg");
        second.learn("arch", "Beta", "beta-pkg");

        let mut merged = MappingStore::from_path(path.clone());
        assert_eq!(merged.get("arch", "Alpha").as_deref(), Some("alpha-pkg"));
        assert_eq!(merged.get("arch", "Beta").as_deref(), Some("beta-pkg"));

        // Ein gelerntes Mapping hebt einen zwischenzeitlichen Negativ-Eintrag auf.
        first.learn_negative("arch", "gamma-pkg");
        second.learn("arch", "Gamma", "gamma-pkg");
        let mut merged = MappingStore::from_path(path.clone());
        assert_eq!(merged.get("arch", "Gamma").as_deref(), Some("gamma-pkg"));
        assert!(!merged.is_negative("arch", "gamma-pkg"));

        let _ = fs::remove_file(path);
    }

    #[test]
    fn geleertes_profil_wird_nicht_wiederhergestellt() {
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
    fn lernspeicher_wird_deterministisch_begrenzt() {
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
        assert!(
            !lock_path_for(&path).exists(),
            "Lock-Datei muss entfernt sein"
        );
        assert!(
            !temp_path_for(&path).exists(),
            "Temp-Datei muss entfernt sein"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn doppelte_alt_eintraege_werden_bereinigt() {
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
    fn lernspeicher_bleibt_abwaertskompatibel() {
        let path = temp_mapping_path("legacy");
        fs::write(&path, "{\"arch:Legacy\":\"legacy-pkg\"}").unwrap();
        let mut store = MappingStore::from_path(path.clone());
        assert_eq!(store.get("arch", "Legacy").as_deref(), Some("legacy-pkg"));
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"packages\""));
        let _ = fs::remove_file(path);
    }
}
