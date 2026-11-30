//! Deterministische Erkennung des Build-Systems anhand von Marker-Dateien.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildSystem {
    Cargo,
    CMake,
    Meson,
    Qmake,
    Go,
    Python,
    Autotools,
    Make,
    Unknown,
}

impl BuildSystem {
    pub fn label(&self) -> &'static str {
        match self {
            BuildSystem::Cargo => "Cargo (Rust)",
            BuildSystem::CMake => "CMake",
            BuildSystem::Meson => "Meson",
            BuildSystem::Qmake => "qmake (.pro)",
            BuildSystem::Go => "Go Modules",
            BuildSystem::Python => "Python (pyproject.toml)",
            BuildSystem::Autotools => "Autotools (configure)",
            BuildSystem::Make => "Makefile",
            BuildSystem::Unknown => "Unknown",
        }
    }

    #[allow(dead_code)]
    pub fn build_command(&self) -> &'static str {
        match self {
            BuildSystem::Cargo => "cargo build --release",
            BuildSystem::CMake => "cmake -S . -B build -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/usr && cmake --build build",
            BuildSystem::Meson => "meson setup build --prefix=/usr && ninja -C build",
            BuildSystem::Qmake => "qmake6 . 2>/dev/null || qmake .; make",
            BuildSystem::Go => "go build -o app .",
            BuildSystem::Python => "python3 -m pip wheel --no-deps -w dist .",
            BuildSystem::Autotools => "./configure --prefix=/usr && make",
            BuildSystem::Make => "make",
            BuildSystem::Unknown => "true",
        }
    }
}

/// Allgemeine, reproduzierbare Struktur-Signatur eines Repositories.
/// Enthält niemals den Projekt- oder Repository-Namen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProjectFingerprint {
    pub signature: String,
    pub build_system: String,
    pub features: Vec<String>,
}

impl ProjectFingerprint {
    pub fn from_root(root: &Path) -> Self {
        let build_system = fingerprint_build_system(root).to_string();
        let mut features = Vec::new();
        if root.join("deps/CMakeLists.txt").is_file() {
            features.push("deps_dir".to_string());
        }
        if root.join("third_party/CMakeLists.txt").is_file() {
            features.push("third_party".to_string());
        }
        if has_repo_script(root) {
            features.push("repo_script".to_string());
        }
        if root.join("PKGBUILD").is_file() {
            features.push("pkgbuild".to_string());
        }
        if is_workspace(root) {
            features.push("workspace".to_string());
        }
        if root.join(".gitmodules").is_file() {
            features.push("submodules".to_string());
        }
        if has_desktop_assets(root) {
            features.push("desktop_assets".to_string());
        }
        let text = fingerprint_text(root);
        if uses_toolkit(&text, &["qt5", "qt6", "find_package(qt", "qmake"]) {
            features.push("qt".to_string());
        }
        if uses_toolkit(&text, &["gtk", "gtkmm", "gtk4"]) {
            features.push("gtk".to_string());
        }
        let signature = if features.is_empty() {
            build_system.clone()
        } else {
            format!("{}+{}", build_system, features.join("+"))
        };
        Self {
            signature,
            build_system,
            features,
        }
    }
}

fn fingerprint_build_system(root: &Path) -> &'static str {
    // Muss dieselbe Rangfolge wie die echte Erkennung nutzen: viele Projekte
    // liefern sowohl `configure.ac` als auch `CMakeLists.txt` mit, gebaut wird
    // aber nach der Detektion (CMake vor Autotools).
    match detect_build_system(root) {
        BuildSystem::Cargo => "cargo",
        BuildSystem::CMake => "cmake",
        BuildSystem::Meson => "meson",
        BuildSystem::Qmake => "qmake",
        BuildSystem::Go => "go",
        BuildSystem::Python => "python",
        BuildSystem::Autotools => "autotools",
        BuildSystem::Make => "make",
        BuildSystem::Unknown => "unknown",
    }
}

/// Zerlegt einen Dateinamen in Wörter: Trennzeichen und CamelCase-Grenzen
/// gelten als Wortgrenzen (`BuildProject.sh` -> `build`, `project`).
fn script_tokens(stem: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut previous: Option<char> = None;
    for ch in stem.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                tokens.push(current.to_ascii_lowercase());
                current.clear();
            }
            previous = None;
            continue;
        }
        if let Some(prev) = previous {
            if prev.is_ascii_lowercase() && ch.is_ascii_uppercase() && !current.is_empty() {
                tokens.push(current.to_ascii_lowercase());
                current.clear();
            }
        }
        current.push(ch);
        previous = Some(ch);
    }
    if !current.is_empty() {
        tokens.push(current.to_ascii_lowercase());
    }
    tokens
}

/// Zerlegt einen Dateinamen in Wörter. Neben Trennzeichen zaehlt auch
/// CamelCase: `BuildMac.sh` besteht aus `build` und `mac`. Ohne diese Trennung
/// galt das Skript als ein Wort und der Plattformfilter griff nicht.
fn script_stem_tokens(stem: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut previous_lower = false;
    for c in stem.chars() {
        if !c.is_ascii_alphanumeric() {
            if !current.is_empty() {
                tokens.push(current.to_ascii_lowercase());
                current.clear();
            }
            previous_lower = false;
            continue;
        }
        if c.is_ascii_uppercase() && previous_lower && !current.is_empty() {
            tokens.push(current.to_ascii_lowercase());
            current.clear();
        }
        current.push(c);
        previous_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
    }
    if !current.is_empty() {
        tokens.push(current.to_ascii_lowercase());
    }
    tokens
}

/// Sucht ein Shell-Skript im Wurzelverzeichnis, das nach Bauen oder
/// Konfigurieren klingt. Bewusst ohne feste Projekt- oder Dateinamen.
pub fn find_build_script(root: &Path) -> Option<String> {
    find_build_script_for(root, "")
}

/// Wie `find_build_script`, bevorzugt aber Skripte für die Ziel-
/// Distributionsfamilie (`arch`, `debian`, `fedora`, `suse`) und ignoriert
/// Skripte für fremde Betriebssysteme. Reine Namensheuristik.
/// Liest die CMake-Flags aus den Bau-Skripten des Projekts.
///
/// Viele Projekte dokumentieren ihre Absicht nur dort (`-DUSE_GTK=3`,
/// `-DSTATIC=1`). Diese Schalter sind Teil des Projekts, kein Sonderfall:
/// Sie werden aus jedem plausiblen Bau-Skript gesammelt, nicht aus einer
/// Liste im Code.
///
/// Ausgeschlossen bleiben Flags, die Ziele oder Pfade setzen - die bestimmt
/// git2pkg selbst (Installationsprefix, Build-Typ, Paketverzeichnis) - sowie
/// Werte mit Shell-Variablen, die hier nicht aufgeloest werden koennen.
pub fn build_script_cmake_flags(root: &Path, family: &str) -> Vec<String> {
    const BLOCKED_FLAGS: &[&str] = &[
        "CMAKE_INSTALL_PREFIX",
        "CMAKE_INSTALL_LIBDIR",
        "CMAKE_INSTALL_BINDIR",
        "CMAKE_BUILD_TYPE",
        "CMAKE_PREFIX_PATH",
        "CMAKE_C_COMPILER",
        "CMAKE_CXX_COMPILER",
        "DESTDIR",
    ];
    const MAX_FLAGS: usize = 12;

    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    const FOREIGN: &[&str] = &[
        "mac", "macos", "osx", "darwin", "windows", "win", "mingw", "msvc", "android", "ios",
        "freebsd", "openbsd", "netbsd",
    ];
    const NOT_A_BUILD: &[&str] = &[
        "docker",
        "container",
        "ci",
        "test",
        "tests",
        "lint",
        "format",
        "fmt",
        "clean",
        "uninstall",
        "doc",
        "docs",
        "example",
        "examples",
        "bench",
        "benchmark",
    ];
    let mut scripts: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| entry.path().is_file().then_some(entry.path()))
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("sh"))
                .unwrap_or(false)
        })
        .filter(|path| {
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default();
            let tokens = script_stem_tokens(stem);
            let blocked = tokens
                .iter()
                .any(|token| NOT_A_BUILD.contains(&token.as_str()) || token.starts_with("docker"));
            let foreign = tokens.iter().any(|token| {
                FOREIGN
                    .iter()
                    .any(|name| token == name || token.starts_with(name))
            });
            !blocked && !foreign
        })
        .collect();
    scripts.sort();

    // Ein Skript hat oft mehrere Zweige (Debug/Release, mit/ohne Testbau) und
    // setzt denselben Schalter unterschiedlich. Widerspruechliche Namen werden
    // deshalb komplett verworfen, statt einen Wert zu raten.
    let mut values: Vec<(String, Vec<String>)> = Vec::new();
    for script in scripts {
        // Ein Skript, das eine andere Distribution nennt, beschreibt deren
        // Paketierung - nicht unsere Konfiguration.
        let stem_lc = script
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let families = [
            ("arch", ["arch", "cachyos", "manjaro"]),
            ("debian", ["debian", "ubuntu", "mint"]),
            ("fedora", ["fedora", "rhel", "centos"]),
            ("suse", ["suse", "opensuse", "sles"]),
        ];
        let names_other_family = families.iter().any(|(key, tokens)| {
            *key != family && tokens.iter().any(|token| stem_lc.contains(token))
        });
        if names_other_family {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&script) else {
            continue;
        };
        for token in text.split_whitespace() {
            let token = token
                .trim_matches(|c: char| c == '"' || c == '\'' || c == '\\' || c == ';' || c == ')');
            // Schalter stehen oft in Zuweisungen: BUILD_ARGS="-DUSE_GTK=3".
            // Deshalb wird "-D" irgendwo im Token gesucht, nicht nur am Anfang.
            let Some(position) = token.find("-D") else {
                continue;
            };
            let before_ok = token[..position]
                .chars()
                .last()
                .map(|c| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(true);
            if !before_ok {
                continue;
            }
            let rest = &token[position + 2..];
            let Some((name, value)) = rest.split_once('=') else {
                continue;
            };
            if name.is_empty()
                || name.len() > 48
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                || BLOCKED_FLAGS.contains(&name)
            {
                continue;
            }
            let value = value.trim_matches(|c: char| c == '"' || c == '\'');
            if value.is_empty()
                || value.len() > 60
                || value.contains('$')
                || value.contains('/')
                || !value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
            {
                continue;
            }
            match values.iter_mut().find(|(known, _)| known == name) {
                Some((_, seen)) => {
                    if !seen.iter().any(|existing| existing == value) {
                        seen.push(value.to_string());
                    }
                }
                None => values.push((name.to_string(), vec![value.to_string()])),
            }
        }
    }

    let mut flags: Vec<String> = Vec::new();
    for (name, seen) in values {
        if seen.len() != 1 {
            continue;
        }
        flags.push(format!("-D{name}={}", seen[0]));
        if flags.len() >= MAX_FLAGS {
            break;
        }
    }
    flags
}

/// Sammelt `-D`-Schalter aus der CI-Konfiguration des Projekts.
///
/// Workflows enthalten oft den kanonischen Linux-Build. Es werden nur Zeilen
/// gelesen, die keine fremde Plattform nennen; damit fallen macOS- und
/// Windows-Jobs heraus, ohne die YAML-Struktur zu interpretieren.
pub fn ci_workflow_cmake_flags(root: &Path) -> Vec<String> {
    const FOREIGN: &[&str] = &[
        "macos", "windows", "msvc", "mingw", "darwin", "osx", "android", "ios",
    ];
    let mut files: Vec<PathBuf> = Vec::new();
    for dir in [".github/workflows", ".gitlab"] {
        let path = root.join(dir);
        if let Ok(entries) = std::fs::read_dir(&path) {
            for entry in entries.flatten() {
                let candidate = entry.path();
                let name = candidate
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if name.ends_with(".yml") || name.ends_with(".yaml") {
                    files.push(candidate);
                }
            }
        }
    }
    for name in [".gitlab-ci.yml", ".gitlab-ci.yaml", "azure-pipelines.yml"] {
        let candidate = root.join(name);
        if candidate.is_file() {
            files.push(candidate);
        }
    }
    files.sort();

    let mut flags: Vec<String> = Vec::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        // `runs-on` bestimmt die Plattform eines Jobs. Fremde Jobs werden bis
        // zum naechsten `runs-on` uebersprungen, statt jede Zeile einzeln zu
        // pruefen - sonst rutschen Flags aus dem macOS-Job durch.
        let mut skip_job = false;
        for line in text.lines() {
            let lower = line.to_ascii_lowercase();
            if let Some(index) = lower.find("runs-on:") {
                let runner = &lower[index + "runs-on:".len()..];
                skip_job = FOREIGN.iter().any(|platform| runner.contains(platform));
                continue;
            }
            if skip_job {
                continue;
            }
            if FOREIGN.iter().any(|platform| lower.contains(platform)) {
                continue;
            }
            for token in line.split_whitespace() {
                let token = token.trim_matches(|c: char| {
                    c == '"' || c == '\'' || c == ';' || c == ')' || c == '\\'
                });
                let Some(rest) = token.strip_prefix("-D") else {
                    continue;
                };
                let Some((name, value)) = rest.split_once('=') else {
                    continue;
                };
                if matches!(
                    name,
                    "CMAKE_INSTALL_PREFIX"
                        | "CMAKE_INSTALL_LIBDIR"
                        | "CMAKE_INSTALL_BINDIR"
                        | "CMAKE_BUILD_TYPE"
                        | "CMAKE_PREFIX_PATH"
                        | "CMAKE_C_COMPILER"
                        | "CMAKE_CXX_COMPILER"
                        | "DESTDIR"
                ) {
                    continue;
                }
                if name.is_empty()
                    || value.is_empty()
                    || name.len() > 48
                    || value.len() > 60
                    || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    || !value
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
                {
                    continue;
                }
                let flag = format!("-D{name}={value}");
                if !flags.contains(&flag) && flags.len() < 8 {
                    flags.push(flag);
                }
            }
        }
    }
    flags
}

/// Flags aus den Bau-Skripten und der CI zusammengefuehrt, ohne Doppelte.
pub fn project_cmake_flags(root: &Path, family: &str) -> Vec<String> {
    let mut flags = build_script_cmake_flags(root, family);
    for flag in ci_workflow_cmake_flags(root) {
        if !flags.contains(&flag) && flags.len() < 10 {
            flags.push(flag);
        }
    }
    flags
}

/// Liest die in `CMakeLists.txt` genannten Pakete und uebersetzt sie in
/// Distributionspakete.
///
/// Die Heilung reagiert sonst erst, wenn CMake abbricht - bei Projekten mit
/// eigenem Superbuild liegen dazwischen viele Minuten. Was das Projekt selbst
/// per `find_package` verlangt, ist dagegen sofort bekannt.
pub fn declared_cmake_packages(root: &Path, package_manager: &str) -> Vec<String> {
    const MAX_PACKAGES: usize = 20;
    // Auch verschachtelte CMakeLists lesen: grosse Projekte deklarieren ihre
    // Abhaengigkeiten oft erst in Unterverzeichnissen (src/<modul>/...).
    // Bau- und Fremdverzeichnisse bleiben aussen vor.
    let mut files: Vec<PathBuf> = Vec::new();
    collect_cmake_files(root, 0, &mut files);
    let mut packages: Vec<String> = Vec::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            let Some(start) = lower.find("find_package") else {
                continue;
            };
            let rest = &trimmed[start + "find_package".len()..];
            let Some(rest) = rest.trim_start().strip_prefix('(') else {
                continue;
            };
            let name: String = rest
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if name.is_empty() || name.len() > 40 {
                continue;
            }
            if let Some(package) =
                crate::core::resolver::distro_package_name(&name, package_manager)
            {
                let package = package.to_string();
                if !packages.contains(&package) {
                    packages.push(package);
                }
                if packages.len() >= MAX_PACKAGES {
                    return packages;
                }
            }
        }
    }
    packages
}

/// Sammelt CMakeLists.txt und *.cmake bis zu einer begrenzten Tiefe.
fn collect_cmake_files(dir: &Path, depth: usize, files: &mut Vec<PathBuf>) {
    const MAX_DEPTH: usize = 3;
    const MAX_FILES: usize = 120;
    if depth > MAX_DEPTH || files.len() >= MAX_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            if matches!(
                name.as_str(),
                "build"
                    | "deps-build"
                    | "deps"
                    | "third_party"
                    | "node_modules"
                    | "target"
                    | "test"
                    | "tests"
                    | "docs"
                    | "doc"
                    | "examples"
                    | "example"
            ) {
                continue;
            }
            collect_cmake_files(&path, depth + 1, files);
        } else if name == "cmakelists.txt" || name.ends_with(".cmake") {
            files.push(path);
            if files.len() >= MAX_FILES {
                return;
            }
        }
    }
}

pub fn find_build_script_for(root: &Path, family: &str) -> Option<String> {
    const BLOCKED: &[&str] = &[
        "test",
        "tests",
        "lint",
        "format",
        "fmt",
        "clean",
        "ci",
        "uninstall",
        "doc",
        "docs",
        "example",
        "examples",
        "sample",
        "samples",
        "bench",
        "benchmark",
        "benchmarks",
        "docker",
        "container",
        "containers",
    ];
    // Nur echte Bau-/Konfigurationsskripte; `install.sh`, `setup.sh` und
    // `package.sh` installieren oder paketieren meist nur und würden den
    // Build-Schritt nicht ersetzen.
    const BUILD: &[&str] = &["build", "compile", "make", "bootstrap", "configure"];
    const FOREIGN: &[&str] = &[
        "mac", "macos", "osx", "darwin", "windows", "mingw", "msvc", "android", "ios", "freebsd",
        "openbsd", "netbsd",
    ];
    let target_tokens: &[&str] = match family {
        "arch" => &["arch", "cachyos", "manjaro", "pacman"],
        "debian" => &["debian", "ubuntu", "mint", "apt"],
        "fedora" => &["fedora", "rhel", "centos", "dnf"],
        "suse" => &["suse", "opensuse", "sles", "zypper"],
        _ => &[],
    };
    let all_family_tokens: &[&str] = &[
        "arch", "cachyos", "manjaro", "pacman", "debian", "ubuntu", "mint", "apt", "fedora",
        "rhel", "centos", "dnf", "suse", "opensuse", "sles", "zypper",
    ];

    let mut candidates: Vec<(u8, String)> = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
        })
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.len() > 3 && name.to_ascii_lowercase().ends_with(".sh"))
        .filter_map(|name| {
            let tokens = script_tokens(&name[..name.len() - 3]);
            if tokens.iter().any(|token| BLOCKED.contains(&token.as_str())) {
                return None;
            }
            if tokens.iter().any(|token| {
                FOREIGN
                    .iter()
                    .any(|foreign| token == foreign || token.starts_with(foreign))
            }) {
                return None;
            }
            let family_match = |token: &str, wanted: &[&str]| {
                if wanted.contains(&token) {
                    return true;
                }
                // Auch zusammengeschriebene Namen wie `buildfedora` erkennen.
                for prefix in BUILD {
                    if let Some(rest) = token.strip_prefix(prefix) {
                        if wanted
                            .iter()
                            .any(|name| rest == *name || rest.starts_with(name))
                        {
                            return true;
                        }
                    }
                }
                false
            };
            let matched_target = !target_tokens.is_empty()
                && tokens
                    .iter()
                    .any(|token| family_match(token, target_tokens));
            let matched_other = !target_tokens.is_empty()
                && !matched_target
                && tokens.iter().any(|token| {
                    all_family_tokens.iter().any(|other| {
                        !target_tokens.contains(other) && family_match(token, &[*other])
                    })
                });
            if matched_other {
                return None;
            }
            let family_rank = if matched_target {
                0
            } else if tokens.iter().any(|token| family_match(token, &["linux"])) {
                1
            } else {
                2
            };
            let priority = BUILD.iter().position(|keyword| {
                tokens
                    .iter()
                    .any(|token| token == keyword || token.starts_with(keyword))
            })?;
            Some(((family_rank * 10 + priority) as u8, name))
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates.into_iter().next().map(|(_, name)| name)
}

fn has_repo_script(root: &Path) -> bool {
    find_build_script(root).is_some()
}

fn is_workspace(root: &Path) -> bool {
    if let Ok(text) = std::fs::read_to_string(root.join("Cargo.toml")) {
        if text.lines().any(|line| line.trim() == "[workspace]") {
            return true;
        }
    }
    root.join("crates").is_dir()
}

fn has_desktop_assets(root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .path()
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.eq_ignore_ascii_case("desktop"))
            .unwrap_or(false)
    })
}

fn fingerprint_text(root: &Path) -> String {
    let mut text = String::new();
    for name in ["CMakeLists.txt", "meson.build"] {
        if let Ok(content) = std::fs::read_to_string(root.join(name)) {
            text.push_str(&content);
            text.push('\n');
        }
    }
    text.to_ascii_lowercase()
}

fn uses_toolkit(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| text.contains(needle))
}

/// CMake-Projekte mit einem Unterverzeichnis `deps/` enthalten lokale Abhängigkeiten
/// in `deps/CMakeLists.txt`, die vor dem Hauptprojekt gebaut werden müssen.
pub fn has_local_deps(root: &Path) -> bool {
    root.join("deps/CMakeLists.txt").is_file() || root.join("third_party/CMakeLists.txt").is_file()
}

/// Generische Erkennung von qmake-Projekten über `.pro`-Dateien.
pub fn has_qmake_project(root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.path().is_file()
            && entry
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("pro"))
                .unwrap_or(false)
    })
}

pub fn detect_build_system(root: &Path) -> BuildSystem {
    if root.join("Cargo.toml").is_file() {
        return BuildSystem::Cargo;
    }
    if root.join("CMakeLists.txt").is_file() {
        return BuildSystem::CMake;
    }
    if root.join("meson.build").is_file() {
        return BuildSystem::Meson;
    }
    if has_qmake_project(root) {
        return BuildSystem::Qmake;
    }
    if root.join("configure.ac").is_file() || root.join("configure").is_file() {
        return BuildSystem::Autotools;
    }

    let markers: &[(&str, BuildSystem)] = &[
        ("go.mod", BuildSystem::Go),
        ("pyproject.toml", BuildSystem::Python),
        ("setup.py", BuildSystem::Python),
        ("setup.cfg", BuildSystem::Python),
        ("Makefile", BuildSystem::Make),
        ("makefile", BuildSystem::Make),
        ("GNUmakefile", BuildSystem::Make),
    ];

    for (file, system) in markers {
        if root.join(file).is_file() {
            return system.clone();
        }
    }
    BuildSystem::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deklarierte_pakete_aus_unterverzeichnissen() {
        let root = std::env::temp_dir().join(format!("g2p-decl2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/example-module")).unwrap();
        std::fs::write(root.join("CMakeLists.txt"), "project(x)\n").unwrap();
        std::fs::write(
            root.join("src/example-module/CMakeLists.txt"),
            "find_package(CGAL REQUIRED)\n",
        )
        .unwrap();
        let packages = declared_cmake_packages(&root, "pacman");
        assert!(packages.contains(&"cgal".to_string()), "{packages:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn deklarierte_cmake_pakete_werden_uebersetzt() {
        let root = std::env::temp_dir().join(format!("g2p-decl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("CMakeLists.txt"),
            "project(x)\nfind_package(GLEW REQUIRED)\nfind_package(TBB)\n# find_package(IGNORED)\nfind_package(UnknownModule123 REQUIRED)\n",
        )
        .unwrap();
        let packages = declared_cmake_packages(&root, "pacman");
        assert!(packages.contains(&"glew".to_string()), "{packages:?}");
        assert!(packages.contains(&"tbb".to_string()), "{packages:?}");
        assert!(!packages.iter().any(|p| p.contains("ignored")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cmake_flags_aus_der_ci() {
        let root = std::env::temp_dir().join(format!("g2p-ci-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".github/workflows")).unwrap();
        std::fs::write(
            root.join(".github/workflows/linux.yml"),
            "jobs:\n  linux:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cmake -S . -B build -DUSE_GTK=3 -DSHARED=ON\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".github/workflows/mac.yml"),
            "jobs:\n  mac:\n    runs-on: macos-latest\n    steps:\n      - run: cmake -DMAC_ONLY=1\n",
        )
        .unwrap();
        let flags = ci_workflow_cmake_flags(&root);
        assert!(flags.contains(&"-DUSE_GTK=3".to_string()), "{flags:?}");
        assert!(flags.contains(&"-DSHARED=ON".to_string()), "{flags:?}");
        assert!(!flags.iter().any(|f| f.contains("MAC_ONLY")), "{flags:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cmake_flags_aus_bau_skripten() {
        let root = std::env::temp_dir().join(format!("g2p-flags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("build_linux.sh"),
            "cmake -S . -B build -DUSE_GTK=3 -DSTATIC=ON \\\n  -DCMAKE_INSTALL_PREFIX=/usr -DVALUE=\"${NOPE}\" -DCOUNT=2\n",
        )
        .unwrap();
        std::fs::write(root.join("README.txt"), "-DIGNORED=1").unwrap();
        let flags = build_script_cmake_flags(&root, "arch");
        assert!(flags.contains(&"-DUSE_GTK=3".to_string()), "{flags:?}");
        assert!(flags.contains(&"-DSTATIC=ON".to_string()), "{flags:?}");
        // Wie im echten Projekt: Schalter in einer Variablenzuweisung.
        std::fs::write(root.join("args.sh"), "BUILD_ARGS=\"-DUSE_TOOLKIT=3\"\n").unwrap();
        let flags = build_script_cmake_flags(&root, "arch");
        assert!(flags.contains(&"-DUSE_TOOLKIT=3".to_string()), "{flags:?}");
        assert!(flags.contains(&"-DCOUNT=2".to_string()), "{flags:?}");
        assert!(!flags.iter().any(|f| f.contains("CMAKE_INSTALL_PREFIX")));
        assert!(!flags.iter().any(|f| f.contains("NOPE")));
        // Widerspruechliche Zweige: der Schalter wird gar nicht uebernommen.
        std::fs::write(
            root.join("other.sh"),
            "cmake -DTOGGLE=1\ncmake -DTOGGLE=0\n",
        )
        .unwrap();
        let flags = build_script_cmake_flags(&root, "arch");
        assert!(!flags.iter().any(|f| f.contains("TOGGLE")), "{flags:?}");
        // CamelCase-Plattformnamen muessen wie getrennte Woerter wirken:
        // `BuildMac.sh` beschreibt macOS und darf Linux-Flags nicht liefern.
        std::fs::write(
            root.join("BuildMac.sh"),
            "cmake -S . -B build -DMAC_ONLY=1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("BuildWindows.sh"),
            "cmake -S . -B build -DWIN_ONLY=1\n",
        )
        .unwrap();
        let flags = build_script_cmake_flags(&root, "arch");
        assert!(!flags.iter().any(|f| f.contains("MAC_ONLY")), "{flags:?}");
        assert!(!flags.iter().any(|f| f.contains("WIN_ONLY")), "{flags:?}");
        let _ = std::fs::remove_dir_all(root);
    }
    use std::fs;

    fn temp_root(name: &str, files: &[&str]) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("git2pkg-detect-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for f in files {
            let path = dir.join(f);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, "").unwrap();
        }
        dir
    }

    #[test]
    fn fingerabdruck_ist_generisch_und_stabil() {
        let root = temp_root(
            "fingerprint",
            &[
                "CMakeLists.txt",
                "deps/CMakeLists.txt",
                "build.sh",
                ".gitmodules",
                "app.desktop",
            ],
        );
        fs::write(root.join("CMakeLists.txt"), "find_package(Qt6 REQUIRED)\n").unwrap();
        let first = ProjectFingerprint::from_root(&root);
        let second = ProjectFingerprint::from_root(&root);
        assert_eq!(first, second);
        assert!(first.signature.starts_with("cmake+"));
        assert!(first.features.contains(&"deps_dir".to_string()));
        assert!(first.features.contains(&"repo_script".to_string()));
        assert!(first.features.contains(&"qt".to_string()));
        assert!(!first.signature.contains("fingerprint"));
    }

    #[test]
    fn fingerprint_folgt_der_echten_erkennung() {
        let root = temp_root("mixed", &["CMakeLists.txt", "configure.ac", "configure"]);
        assert_eq!(detect_build_system(&root), BuildSystem::CMake);
        let fingerprint = ProjectFingerprint::from_root(&root);
        assert_eq!(fingerprint.build_system, "cmake");
        assert_eq!(fingerprint.signature, "cmake");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn erkennt_cargo() {
        let root = temp_root("cargo", &["Cargo.toml", "Makefile"]);
        assert_eq!(detect_build_system(&root), BuildSystem::Cargo);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn erkennt_python_setup_py() {
        let root = temp_root("py-setup", &["setup.py"]);
        assert_eq!(detect_build_system(&root), BuildSystem::Python);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn erkennt_autotools() {
        let root = temp_root("autotools", &["configure.ac", "Makefile.am"]);
        assert_eq!(detect_build_system(&root), BuildSystem::Autotools);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn erkennt_cmake_und_meson() {
        let cmake = temp_root("cmake", &["CMakeLists.txt"]);
        assert_eq!(detect_build_system(&cmake), BuildSystem::CMake);
        fs::remove_dir_all(cmake).unwrap();

        let meson = temp_root("meson", &["meson.build"]);
        assert_eq!(detect_build_system(&meson), BuildSystem::Meson);
        fs::remove_dir_all(meson).unwrap();
    }

    #[test]
    fn erkennt_go_python_make() {
        let go = temp_root("go", &["go.mod"]);
        assert_eq!(detect_build_system(&go), BuildSystem::Go);
        fs::remove_dir_all(go).unwrap();

        let py = temp_root("py", &["pyproject.toml"]);
        assert_eq!(detect_build_system(&py), BuildSystem::Python);
        fs::remove_dir_all(py).unwrap();

        let mk = temp_root("mk", &["Makefile"]);
        assert_eq!(detect_build_system(&mk), BuildSystem::Make);
        fs::remove_dir_all(mk).unwrap();
    }

    #[test]
    fn erkennt_qmake_nur_ohne_cmake() {
        let pro = temp_root("qmake", &["src.pro"]);
        assert_eq!(detect_build_system(&pro), BuildSystem::Qmake);
        fs::remove_dir_all(pro).unwrap();

        let both = temp_root("qmake-cmake", &["src.pro", "CMakeLists.txt"]);
        assert_eq!(detect_build_system(&both), BuildSystem::CMake);
        fs::remove_dir_all(both).unwrap();
    }

    #[test]
    fn erkennt_deps_cmake() {
        let root = temp_root("deps", &["CMakeLists.txt", "deps/CMakeLists.txt"]);
        assert!(has_local_deps(&root));
        fs::remove_dir_all(root).unwrap();

        let third = temp_root("third", &["CMakeLists.txt", "third_party/CMakeLists.txt"]);
        assert!(has_local_deps(&third));
        fs::remove_dir_all(third).unwrap();
    }

    #[test]
    fn build_skripte_werden_nach_ziel_distro_gewaehlt() {
        let root = temp_root(
            "script-family",
            &["BuildFedora.sh", "BuildLinux.sh", "BuildMac.sh"],
        );
        assert_eq!(
            find_build_script_for(&root, "arch").as_deref(),
            Some("BuildLinux.sh")
        );
        assert_eq!(
            find_build_script_for(&root, "debian").as_deref(),
            Some("BuildLinux.sh")
        );
        assert_eq!(
            find_build_script_for(&root, "suse").as_deref(),
            Some("BuildLinux.sh")
        );
        assert_eq!(
            find_build_script_for(&root, "fedora").as_deref(),
            Some("BuildFedora.sh")
        );
        fs::remove_dir_all(root).unwrap();

        let foreign = temp_root("script-foreign", &["BuildMac.sh"]);
        assert!(find_build_script_for(&foreign, "arch").is_none());
        fs::remove_dir_all(foreign).unwrap();
    }

    #[test]
    fn unbekannt_ohne_marker() {
        let root = temp_root("none", &["README.md"]);
        assert_eq!(detect_build_system(&root), BuildSystem::Unknown);
        fs::remove_dir_all(root).unwrap();
    }
}
