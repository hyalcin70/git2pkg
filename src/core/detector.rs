//! Deterministic detection of the build system from marker files.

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

    /// Stable, lower-case name used in data files (healing rules, structure
    /// signatures). `label()` is display text and must never be compared.
    pub fn key(&self) -> &'static str {
        match self {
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

    #[allow(dead_code)]
    pub fn build_command(&self) -> &'static str {
        match self {
            BuildSystem::Cargo => "cargo build --release",
            BuildSystem::CMake => "cmake -S . -B build -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/usr && cmake --build build",
            BuildSystem::Meson => "meson setup build --prefix=/usr --wrap-mode=nodownload && ninja -C build",
            BuildSystem::Qmake => "qmake6 . 2>/dev/null || qmake .; make",
            BuildSystem::Go => "go build -o app .",
            BuildSystem::Python => "python3 -m pip wheel --no-deps -w dist .",
            BuildSystem::Autotools => "./configure --prefix=/usr && make",
            BuildSystem::Make => "make",
            BuildSystem::Unknown => "true",
        }
    }
}

/// One build track next to the primary system, for example a web frontend or
/// a documentation generator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BuildTrack {
    /// What the track produces, for example `web-frontend` or `docs`.
    #[serde(default)]
    pub kind: String,
    /// Detail within the kind, for example the package manager or generator.
    #[serde(default)]
    pub detail: String,
}

impl BuildTrack {
    fn new(kind: &str, detail: &str) -> Self {
        Self {
            kind: kind.to_string(),
            detail: detail.to_string(),
        }
    }

    /// One stable label: `web-frontend:pnpm` or `systemd-units`.
    pub fn label(&self) -> String {
        if self.detail.is_empty() {
            self.kind.clone()
        } else {
            format!("{}:{}", self.kind, self.detail)
        }
    }
}

/// What a repository is made of: one primary build system and the side tracks
/// that accompany it. Never contains a project or repository name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepoProfile {
    pub primary: String,
    pub side_tracks: Vec<BuildTrack>,
}

impl RepoProfile {
    pub fn from_root(root: &Path) -> Self {
        let primary = detect_build_system(root).key().to_string();
        let mut side_tracks = Vec::new();
        if let Some(manager) = web_frontend_manager(root) {
            side_tracks.push(BuildTrack::new("web-frontend", &manager));
        }
        if let Some(generator) = documentation_generator(root) {
            side_tracks.push(BuildTrack::new("docs", &generator));
        }
        if has_systemd_units(root) {
            side_tracks.push(BuildTrack::new("systemd-units", ""));
        }
        if has_shell_completions(root) {
            side_tracks.push(BuildTrack::new("shell-completions", ""));
        }
        side_tracks.sort_by_key(|track| track.label());
        Self {
            primary,
            side_tracks,
        }
    }

    /// Combined key, primary first: `python+web-frontend:pnpm+docs:sphinx`.
    pub fn key(&self) -> String {
        let mut key = self.primary.clone();
        for track in &self.side_tracks {
            key.push('+');
            key.push_str(&track.label());
        }
        key
    }

    /// Recipe keys from the most specific to the plain primary track. Every
    /// subset of the side tracks is included, so a project reuses only recipes
    /// whose tracks it really has: a Python-only project never matches a
    /// recipe learned from Python + web frontend.
    pub fn recipe_keys(&self) -> Vec<String> {
        let labels: Vec<String> = self.side_tracks.iter().map(BuildTrack::label).collect();
        let mut keys = Vec::new();
        // Larger subsets first: the exact composition, then every leaner one.
        for size in (0..=labels.len()).rev() {
            for mask in 0..(1usize << labels.len()) {
                if mask.count_ones() as usize != size {
                    continue;
                }
                let mut key = self.primary.clone();
                for (index, label) in labels.iter().enumerate() {
                    if mask & (1 << index) != 0 {
                        key.push('+');
                        key.push_str(label);
                    }
                }
                keys.push(key);
            }
        }
        keys
    }

    /// One line for the build log.
    pub fn log_line(&self) -> String {
        let tracks = self
            .side_tracks
            .iter()
            .map(BuildTrack::label)
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "[profile] primary={}, side_tracks=[{}]",
            self.primary, tracks
        )
    }
}

/// Directories of a repository that may hold a web frontend.
pub const FRONTEND_DIRS: &[&str] = &["src-ui", "frontend"];

/// Directory that holds a web frontend and its package manager.
fn web_frontend_manager(root: &Path) -> Option<String> {
    let ui = FRONTEND_DIRS
        .iter()
        .map(|dir| root.join(dir))
        .find(|dir| dir.join("package.json").is_file())?;
    let declared = package_manager_field(&ui);
    if ui.join("pnpm-lock.yaml").is_file() || declared.as_deref() == Some("pnpm") {
        return Some("pnpm".to_string());
    }
    if ui.join("yarn.lock").is_file() || declared.as_deref() == Some("yarn") {
        return Some("yarn".to_string());
    }
    Some("npm".to_string())
}

/// `"packageManager": "pnpm@9.1.0"` from the frontend's package.json.
fn package_manager_field(ui: &Path) -> Option<String> {
    let text = std::fs::read_to_string(ui.join("package.json")).ok()?;
    let re = regex::Regex::new(r#""packageManager"\s*:\s*"([^"@]+)"#).ok()?;
    re.captures(&text).map(|caps| caps[1].to_ascii_lowercase())
}

fn documentation_generator(root: &Path) -> Option<String> {
    if root.join("docs/conf.py").is_file() {
        return Some("sphinx".to_string());
    }
    if root.join("mkdocs.yml").is_file() || root.join("mkdocs.yaml").is_file() {
        return Some("mkdocs".to_string());
    }
    for config in ["docusaurus.config.js", "docusaurus.config.ts"] {
        if root.join(config).is_file() {
            return Some("docusaurus".to_string());
        }
    }
    None
}

fn has_systemd_units(root: &Path) -> bool {
    std::fs::read_dir(root.join("packaging/systemd"))
        .map(|entries| {
            entries.flatten().any(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "service")
            })
        })
        .unwrap_or(false)
}

fn has_shell_completions(root: &Path) -> bool {
    ["completions", "packaging/completions"].iter().any(|dir| {
        std::fs::read_dir(root.join(dir))
            .map(|entries| {
                entries.flatten().any(|entry| {
                    matches!(
                        entry
                            .path()
                            .extension()
                            .and_then(|extension| extension.to_str()),
                        Some("bash" | "fish" | "zsh")
                    )
                })
            })
            .unwrap_or(false)
    })
}

/// Generic, reproducible structure signature of a repository.
/// Never contains the project or repository name.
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
    // Must use the same ranking as the real detection: many projects ship both
    // `configure.ac` and `CMakeLists.txt`, but are built according to the
    // detection (CMake before Autotools).
    detect_build_system(root).key()
}

/// Splits a file name into words: separators and CamelCase boundaries count
/// as word boundaries (`BuildProject.sh` -> `build`, `project`).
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

/// Splits a file name into words. Besides separators, CamelCase counts too:
/// `BuildMac.sh` consists of `build` and `mac`. Without this split the script
/// counted as one word and the platform filter did not match.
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

/// Words that name a distribution family in a script file name.
const FAMILY_TOKENS: &[(&str, &[&str])] = &[
    (
        "arch",
        &["arch", "archlinux", "cachyos", "manjaro", "pacman"],
    ),
    ("debian", &["debian", "ubuntu", "mint", "apt"]),
    ("fedora", &["fedora", "rhel", "centos", "dnf"]),
    ("suse", &["suse", "opensuse", "sles", "zypper"]),
];

/// Words that name a foreign operating system.
const FOREIGN_OS_TOKENS: &[&str] = &[
    "mac", "macos", "macosx", "osx", "darwin", "windows", "win", "mingw", "msvc", "android", "ios",
    "freebsd", "openbsd", "netbsd",
];

/// Verbs that mark a build script, in order of preference.
const BUILD_WORDS: &[&str] = &["build", "compile", "make", "bootstrap", "configure"];

/// The words of a script name plus every adjacent pair, so that CamelCase
/// names such as `MacOS`, `MinGW` or `CentOS` are recognized as one word.
fn words_with_pairs(tokens: &[String]) -> Vec<String> {
    let mut words = tokens.to_vec();
    words.extend(tokens.windows(2).map(|pair| pair.concat()));
    words
}

/// Whole-word match, ignoring a trailing version (`win32`, `ubuntu24`) and
/// allowing a glued build verb (`buildfedora`). Never a substring match.
fn word_matches(word: &str, wanted: &[&str]) -> bool {
    let is_wanted = |candidate: &str| {
        wanted.contains(&candidate)
            || wanted.contains(&candidate.trim_end_matches(|c: char| c.is_ascii_digit()))
    };
    is_wanted(word)
        || BUILD_WORDS
            .iter()
            .any(|verb| word.strip_prefix(verb).is_some_and(is_wanted))
}

/// True when the name belongs to another distribution family than `family`.
/// A name that also names the target family stays.
fn names_other_family(words: &[String], family: &str) -> bool {
    let names = |tokens: &[&str]| words.iter().any(|word| word_matches(word, tokens));
    let mut other = false;
    for (key, tokens) in FAMILY_TOKENS {
        if names(tokens) {
            if *key == family {
                return false;
            }
            other = true;
        }
    }
    other
}

/// CMake switches git2pkg determines itself.
const BLOCKED_CMAKE_FLAGS: &[&str] = &[
    "CMAKE_INSTALL_PREFIX",
    "CMAKE_INSTALL_LIBDIR",
    "CMAKE_INSTALL_BINDIR",
    "CMAKE_BUILD_TYPE",
    "CMAKE_PREFIX_PATH",
    "CMAKE_C_COMPILER",
    "CMAKE_CXX_COMPILER",
    "CMAKE_SYSTEM_NAME",
    "CMAKE_SYSTEM_PROCESSOR",
    "CMAKE_BUILD_WITH_INSTALL_RPATH",
    "CMAKE_INSTALL_RPATH",
    "DESTDIR",
];
const MAX_SCRIPT_CMAKE_FLAGS: usize = 12;
const MAX_CI_CMAKE_FLAGS: usize = 8;
/// Room for both sources, so script flags never push out the CI flags.
const MAX_PROJECT_CMAKE_FLAGS: usize = MAX_SCRIPT_CMAKE_FLAGS + MAX_CI_CMAKE_FLAGS;

/// Looks for a shell script in the root directory whose name sounds like
/// building or configuring. Deliberately without fixed project or file names.
pub fn find_build_script(root: &Path) -> Option<String> {
    find_build_script_for(root, "")
}

/// Like `find_build_script`, but prefers scripts for the target distribution
/// family (`arch`, `debian`, `fedora`, `suse`) and ignores scripts for foreign
/// operating systems. Pure name heuristic.
/// Removes a shell comment outside quoted strings.
fn strip_shell_comment(line: &str) -> String {
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut word_start = true;
    for ch in line.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            word_start = false;
            continue;
        }
        if let Some(q) = quote {
            out.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\\' => {
                out.push(ch);
                escaped = true;
                word_start = false;
            }
            '"' | '\'' => {
                out.push(ch);
                quote = Some(ch);
                word_start = false;
            }
            '#' if word_start => break,
            _ => {
                out.push(ch);
                word_start = ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | '(' | ')');
            }
        }
    }
    out
}

/// One shell word with whether it contained quoting; keywords only match
/// outside quotes, while conditions keep quoted variable names for inspection.
struct ShellWord {
    text: String,
    quoted: bool,
}

fn shell_words(line: &str) -> Vec<ShellWord> {
    let code = strip_shell_comment(line);
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in code.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            quoted = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            quoted = true;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            quoted = true;
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            quoted = true;
            continue;
        }
        if ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | '(' | ')') {
            if !current.is_empty() {
                words.push(ShellWord {
                    text: std::mem::take(&mut current),
                    quoted,
                });
                quoted = false;
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        words.push(ShellWord {
            text: current,
            quoted,
        });
    }
    words
}

/// A condition that selects a release, signing, test, debug or other developer
/// mode must not become the default of a distribution build.
fn condition_selects_variant(condition: &str) -> bool {
    const MODE_WORDS: &[&str] = &[
        "test",
        "tests",
        "testing",
        "debug",
        "release",
        "sign",
        "signed",
        "signing",
        "sig",
        "coverage",
        "bench",
        "benchmark",
        "asan",
        "sanitize",
        "profile",
        "doc",
        "docs",
    ];
    condition
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| MODE_WORDS.contains(&word))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellBlock {
    If,
    Case,
    Loop,
}

struct ShellFrame {
    kind: ShellBlock,
    skip: bool,
}

fn shell_words_until_then(words: &[ShellWord], mut index: usize) -> (String, usize) {
    let mut condition = Vec::new();
    while index < words.len() {
        if !words[index].quoted && words[index].text == "then" {
            index += 1;
            break;
        }
        condition.push(words[index].text.as_str());
        index += 1;
    }
    (condition.join(" "), index)
}

/// Updates the control-block stack for one shell line. `case`/loop blocks are
/// always skipped (option/variant arms); an `if` is skipped only when its
/// condition selects a developer/release/test/signing mode, and its `else`
/// branch clears that skip so the default configuration is still read.
fn update_shell_frames(line: &str, stack: &mut Vec<ShellFrame>) {
    let words = shell_words(line);
    let mut index = 0usize;
    while index < words.len() {
        let word = &words[index];
        if word.quoted {
            index += 1;
            continue;
        }
        match word.text.as_str() {
            "if" => {
                let (condition, next) = shell_words_until_then(&words, index + 1);
                stack.push(ShellFrame {
                    kind: ShellBlock::If,
                    skip: condition_selects_variant(&condition),
                });
                index = next;
                continue;
            }
            "elif" => {
                let (condition, next) = shell_words_until_then(&words, index + 1);
                if let Some(frame) = stack
                    .iter_mut()
                    .rev()
                    .find(|frame| frame.kind == ShellBlock::If)
                {
                    frame.skip = condition_selects_variant(&condition);
                }
                index = next;
                continue;
            }
            "else" => {
                if let Some(frame) = stack
                    .iter_mut()
                    .rev()
                    .find(|frame| frame.kind == ShellBlock::If)
                {
                    frame.skip = false;
                }
            }
            "case" => stack.push(ShellFrame {
                kind: ShellBlock::Case,
                skip: true,
            }),
            "for" | "while" | "until" | "select" => stack.push(ShellFrame {
                kind: ShellBlock::Loop,
                skip: true,
            }),
            "esac" => {
                if let Some(pos) = stack
                    .iter()
                    .rposition(|frame| frame.kind == ShellBlock::Case)
                {
                    stack.remove(pos);
                }
            }
            "done" => {
                if let Some(pos) = stack
                    .iter()
                    .rposition(|frame| frame.kind == ShellBlock::Loop)
                {
                    stack.remove(pos);
                }
            }
            "fi" => {
                if let Some(pos) = stack.iter().rposition(|frame| frame.kind == ShellBlock::If) {
                    stack.remove(pos);
                }
            }
            _ => {}
        }
        index += 1;
    }
}

/// Reads the CMake flags from the project's build scripts.
///
/// Many projects document their intent only there (`-DUSE_GTK=3`,
/// `-DSTATIC=1`). These switches are part of the project, not a special case:
/// they are collected from every plausible build script, not from a list in
/// the code.
///
/// Shell control structures are respected: `case` and loop blocks and `if`
/// branches guarded by developer/release/test/signing mode variables are
/// skipped (their `else` branch is the default), while flags inside ordinary
/// build-configuration conditions are kept.
///
/// Flags that set targets or paths stay excluded - git2pkg determines those
/// itself (install prefix, build type, package directory) - as do values with
/// shell variables, which cannot be resolved here.
pub fn build_script_cmake_flags(root: &Path, family: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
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
        "create",
        "package",
        "packaging",
        "appimage",
        "flatpak",
        "snap",
        "bundle",
        "deploy",
        "installer",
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
            let foreign = words_with_pairs(&tokens)
                .iter()
                .any(|word| word_matches(word, FOREIGN_OS_TOKENS));
            !blocked && !foreign
        })
        .collect();
    scripts.sort();

    // A script often has several branches (debug/release, with/without tests)
    // and sets the same switch differently. Conflicting names are therefore
    // dropped entirely instead of guessing a value.
    let mut values: Vec<(String, Vec<String>)> = Vec::new();
    for script in scripts {
        // A script that names another distribution describes its packaging -
        // not our configuration.
        let stem = script
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default();
        if names_other_family(&words_with_pairs(&script_stem_tokens(stem)), family) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&script) else {
            continue;
        };
        let mut frames: Vec<ShellFrame> = Vec::new();
        for line in text.lines() {
            let code = strip_shell_comment(line);
            update_shell_frames(&code, &mut frames);
            if frames.iter().any(|frame| frame.skip) {
                continue;
            }
            for token in code.split_whitespace() {
                let token = token.trim_matches(|c: char| {
                    c == '"' || c == '\'' || c == '\\' || c == ';' || c == ')'
                });
                // Switches often sit in assignments: BUILD_ARGS="-DUSE_GTK=3".
                // So "-D" is searched anywhere in the token, not only at the start.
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
                    || BLOCKED_CMAKE_FLAGS.contains(&name)
                    || is_developer_cmake_flag(name)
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
    }

    let mut flags: Vec<String> = Vec::new();
    for (name, seen) in values {
        if seen.len() != 1 {
            continue;
        }
        flags.push(format!("-D{name}={}", seen[0]));
        if flags.len() >= MAX_SCRIPT_CMAKE_FLAGS {
            break;
        }
    }
    flags
}

/// Collects `-D` switches from the project's CI configuration.
///
/// Workflows often contain the canonical Linux build. Only lines that name no
/// foreign platform are read; that removes macOS and Windows jobs without
/// interpreting the YAML structure.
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
                let developer_job = [
                    "lint",
                    "tidy",
                    "format",
                    "coverage",
                    "analysis",
                    "docs",
                    "doc-",
                    "documentation",
                ]
                .iter()
                .any(|token| name.contains(token));
                if !developer_job && (name.ends_with(".yml") || name.ends_with(".yaml")) {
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
        // `runs-on` determines the platform of a job. Foreign jobs are skipped
        // until the next `runs-on` instead of checking every line individually
        // - otherwise flags from the macOS job slip through.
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
                if BLOCKED_CMAKE_FLAGS.contains(&name) {
                    continue;
                }
                if is_developer_cmake_flag(name) {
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
                if !flags.contains(&flag) && flags.len() < MAX_CI_CMAKE_FLAGS {
                    flags.push(flag);
                }
            }
        }
    }
    flags
}

/// A developer/quality gate does not describe the distribution build and may
/// require tools (clang-tidy) that a package build does not install.
fn is_developer_cmake_flag(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.ends_with("_CLANG_TIDY") || upper == "CMAKE_COMPILE_WARNING_AS_ERROR"
}

/// Flags from build scripts and CI merged, without duplicates.
pub fn project_cmake_flags(root: &Path, family: &str) -> Vec<String> {
    let mut flags = build_script_cmake_flags(root, family);
    for flag in ci_workflow_cmake_flags(root) {
        if !flags.contains(&flag) && flags.len() < MAX_PROJECT_CMAKE_FLAGS {
            flags.push(flag);
        }
    }
    flags
}

/// Reads the packages named in `CMakeLists.txt` and translates them into
/// distribution packages.
///
/// Healing otherwise reacts only when CMake aborts - for projects with their
/// own superbuild many minutes pass in between. What the project itself
/// requires via `find_package`, by contrast, is known immediately.
/// Raw `find_package(...)` names from the project's own CMake files.
///
/// The package mapping loses the spelling: `find_package(TBB)` becomes the
/// package `tbb-devel`, while CMake needs `TBB_DIR`. These names keep it.
#[allow(dead_code)]
pub fn declared_cmake_modules(root: &Path) -> Vec<String> {
    const MAX_MODULES: usize = 40;
    let mut files: Vec<PathBuf> = Vec::new();
    collect_cmake_files(root, 0, &mut files);
    let mut modules: Vec<String> = Vec::new();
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
            if !modules.iter().any(|seen| seen.eq_ignore_ascii_case(&name)) {
                modules.push(name);
            }
            if modules.len() >= MAX_MODULES {
                return modules;
            }
        }
    }
    modules
}

pub fn declared_cmake_packages(root: &Path, package_manager: &str) -> Vec<String> {
    const MAX_PACKAGES: usize = 20;
    // Read nested CMakeLists too: large projects often declare their
    // dependencies only in subdirectories (src/<module>/...).
    // Build and foreign directories stay excluded.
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

/// Collects CMakeLists.txt and *.cmake up to a limited depth.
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
    // Only real build/configuration scripts (`BUILD_WORDS`); `install.sh`,
    // `setup.sh` and `package.sh` usually only install or package and would
    // not replace the build step.
    let target_tokens: &[&str] = FAMILY_TOKENS
        .iter()
        .find(|(key, _)| *key == family)
        .map(|(_, tokens)| *tokens)
        .unwrap_or_default();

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
            let words = words_with_pairs(&tokens);
            if words
                .iter()
                .any(|word| word_matches(word, FOREIGN_OS_TOKENS))
            {
                return None;
            }
            if !target_tokens.is_empty() && names_other_family(&words, family) {
                return None;
            }
            let matched_target = words.iter().any(|word| word_matches(word, target_tokens));
            let family_rank = if matched_target {
                0
            } else if words.iter().any(|word| word_matches(word, &["linux"])) {
                1
            } else {
                2
            };
            let priority = BUILD_WORDS.iter().position(|keyword| {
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
    let cmake_manifest = if detect_build_system(root) == BuildSystem::CMake {
        cmake_manifest(root)
    } else {
        root.join("CMakeLists.txt")
    };
    for path in [cmake_manifest, root.join("meson.build")] {
        if let Ok(content) = std::fs::read_to_string(path) {
            text.push_str(&content);
            text.push('\n');
        }
    }
    text.to_ascii_lowercase()
}

fn uses_toolkit(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| text.contains(needle))
}

/// CMake projects with a `deps/` subdirectory contain local dependencies in
/// `deps/CMakeLists.txt` that must be built before the main project.
pub fn has_local_deps(root: &Path) -> bool {
    root.join("deps/CMakeLists.txt").is_file() || root.join("third_party/CMakeLists.txt").is_file()
}

/// Generic detection of qmake projects via `.pro` files.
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

/// Technical signature of a repository.
///
/// It describes what a build needs - build system, structural traits and the
/// pkg-config modules the project asks for - and the target family. It contains
/// no URL and no project name, so learned healing blocks can be shared between
/// projects with the same structure.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepoSignature {
    pub build_system: String,
    pub features: Vec<String>,
    pub pkg_config_modules: Vec<String>,
    pub family: String,
}

impl RepoSignature {
    pub fn from_root(root: &Path, family: &str) -> Self {
        let fingerprint = ProjectFingerprint::from_root(root);
        let mut features = fingerprint.features;
        if root.join("autogen.sh").is_file() || root.join("bootstrap").is_file() {
            features.push("autogen".to_string());
        }
        if mentions_intltool(root) {
            features.push("intltool".to_string());
        }
        features.sort();
        features.dedup();
        let mut pkg_config_modules = declared_pkg_config_modules(root);
        pkg_config_modules.sort();
        pkg_config_modules.dedup();
        Self {
            build_system: fingerprint.build_system,
            features,
            pkg_config_modules,
            family: family.to_string(),
        }
    }

    /// Stable key for the learning store: family, build system, traits and the
    /// requested pkg-config modules.
    pub fn key(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.family,
            self.build_system,
            self.features.join("+"),
            self.pkg_config_modules.join(",")
        )
    }
}

fn mentions_intltool(root: &Path) -> bool {
    ["configure.ac", "configure.in", "Makefile.am", "meson.build"]
        .iter()
        .filter_map(|name| std::fs::read_to_string(root.join(name)).ok())
        .any(|text| text.to_ascii_lowercase().contains("intltool"))
}

fn declared_pkg_config_modules(root: &Path) -> Vec<String> {
    let mut modules = Vec::new();
    for name in [
        "configure.ac",
        "configure.in",
        "CMakeLists.txt",
        "meson.build",
    ] {
        let Ok(text) = std::fs::read_to_string(root.join(name)) else {
            continue;
        };
        for line in text.lines() {
            let lower = line.to_ascii_lowercase();
            let Some(position) = lower.find("pkg_check_modules") else {
                continue;
            };
            let rest = line[position + "pkg_check_modules".len()..].trim_start();
            let rest = rest.strip_prefix('(').unwrap_or(rest);
            let mut parts = rest.split(',');
            let first = parts.next().unwrap_or("");
            if first.trim_start().starts_with('[') {
                // Autotools: PKG_CHECK_MODULES([PREFIX], [module >= version])
                let second = parts.next().unwrap_or("");
                let body = second.trim_start().trim_start_matches('[');
                if let Some(module) = body.split_whitespace().next() {
                    push_pkg_module(&mut modules, module);
                }
            } else {
                // Meson/CMake: pkg_check_modules(PREFIX [REQUIRED] module ...)
                for token in first.split_whitespace().skip(1) {
                    push_pkg_module(&mut modules, token);
                }
            }
        }
    }
    modules
}

fn push_pkg_module(modules: &mut Vec<String>, token: &str) {
    let token = token
        .trim_matches(|ch: char| "()[]'\"".contains(ch))
        .to_ascii_lowercase();
    if token.is_empty() || token.len() > 64 {
        return;
    }
    if matches!(
        token.as_str(),
        "required" | "quiet" | "imported_target" | "global" | "no_cmake_module" | "found" | "not"
    ) {
        return;
    }
    let valid = token
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || "+._-".contains(ch));
    if valid
        && token
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
    {
        modules.push(token);
    }
}

/// A root Makefile that only runs packaging/release helper scripts does not
/// describe the project build. Recipes that invoke a compiler or build tool
/// still count as a real Makefile build.
fn makefile_is_release_wrapper(text: &str) -> bool {
    let mut recipes = 0usize;
    for line in text.lines() {
        let Some(recipe) = line.strip_prefix('\t') else {
            continue;
        };
        let recipe = recipe.trim().to_ascii_lowercase();
        if recipe.is_empty() || recipe.starts_with('#') {
            continue;
        }
        recipes += 1;
        let build_tool = [
            "$(cc)", "${cc}", "$(cxx)", "${cxx}", "$(make)", "${make}", "gcc", "g++", "clang",
            "rustc", "cargo", "cmake", "meson", "ninja", "javac", "go build",
        ]
        .iter()
        .any(|tool| recipe.contains(tool))
            || ["cc ", "c++ ", "ld ", "ar "]
                .iter()
                .any(|tool| recipe == *tool || recipe.starts_with(tool))
            || recipe.contains(" make ")
            || recipe.starts_with("make ");
        if build_tool {
            return false;
        }
    }
    recipes > 0
}

fn root_makefile_text(root: &Path) -> Option<String> {
    ["Makefile", "makefile", "GNUmakefile"]
        .iter()
        .find_map(|name| std::fs::read_to_string(root.join(name)).ok())
}

/// Directory of the CMake project relative to the repository root.
///
/// Most projects keep `CMakeLists.txt` at the root. Some wrap a CMake build in
/// a root Makefile that only delegates to packaging/release helpers and keep
/// the actual project in `src/`. Such a helper must not hide the CMake build.
pub fn cmake_source_dir(root: &Path) -> Option<&'static str> {
    if root.join("CMakeLists.txt").is_file() {
        return Some(".");
    }
    if !root.join("src/CMakeLists.txt").is_file() {
        return None;
    }
    if root_makefile_text(root).is_some_and(|text| !makefile_is_release_wrapper(&text)) {
        return None;
    }
    Some("src")
}

/// Main `CMakeLists.txt` of the detected project (root or nested source dir).
pub fn cmake_manifest(root: &Path) -> PathBuf {
    root.join(cmake_source_dir(root).unwrap_or("."))
        .join("CMakeLists.txt")
}

pub fn detect_build_system(root: &Path) -> BuildSystem {
    if root.join("Cargo.toml").is_file() && !cargo_is_component_workspace(root) {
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
    for (file, system) in [
        ("go.mod", BuildSystem::Go),
        ("pyproject.toml", BuildSystem::Python),
        ("setup.py", BuildSystem::Python),
        ("setup.cfg", BuildSystem::Python),
    ] {
        if root.join(file).is_file() {
            return system;
        }
    }
    if root_makefile_text(root).is_some() {
        if cmake_source_dir(root).is_some() {
            return BuildSystem::CMake;
        }
        return BuildSystem::Make;
    }
    if cmake_source_dir(root).is_some() {
        return BuildSystem::CMake;
    }
    BuildSystem::Unknown
}

/// A root Cargo workspace whose members all live below one subdirectory is a
/// component of a project that another build system builds - a Rust library
/// folder beside a C/C++ application, for example. Such a workspace must not
/// hide the Makefile/CMake/Meson build of the actual application.
fn cargo_is_component_workspace(root: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join("Cargo.toml")) else {
        return false;
    };
    if text
        .lines()
        .any(|line| line.trim_start().starts_with("[package]"))
    {
        return false;
    }
    let Some(members) = workspace_members(&text) else {
        return false;
    };
    if members.is_empty() {
        return false;
    }
    let Some(first) = members[0].split('/').next() else {
        return false;
    };
    if first.is_empty() || first == "." {
        return false;
    }
    if !members
        .iter()
        .all(|member| member.split('/').next() == Some(first))
    {
        return false;
    }
    [
        "CMakeLists.txt",
        "meson.build",
        "configure.ac",
        "configure",
        "Makefile",
        "makefile",
        "GNUmakefile",
    ]
    .iter()
    .any(|file| root.join(file).is_file())
}

/// Quoted members of a `[workspace] members = [ ... ]` list.
fn workspace_members(text: &str) -> Option<Vec<String>> {
    let start = text.find("members")?;
    let rest = &text[start..];
    let open = rest.find('[')?;
    let mut rest = &rest[open + 1..];
    let mut members = Vec::new();
    while let Some(quote) = rest.find('"') {
        if rest.find(']').is_some_and(|closing| closing < quote) {
            break;
        }
        let after = &rest[quote + 1..];
        let Some(end) = after.find('"') else {
            break;
        };
        members.push(after[..end].to_string());
        rest = &after[end + 1..];
    }
    Some(members)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_profile_reports_the_primary_and_side_tracks() {
        let root = std::env::temp_dir().join(format!("git2pkg-profile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src-ui")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::create_dir_all(root.join("packaging/systemd")).unwrap();
        std::fs::create_dir_all(root.join("packaging/completions")).unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
        std::fs::write(root.join("src-ui/package.json"), "{}").unwrap();
        std::fs::write(root.join("src-ui/pnpm-lock.yaml"), "lockfileVersion: 9\n").unwrap();
        std::fs::write(root.join("docs/conf.py"), "").unwrap();
        std::fs::write(root.join("packaging/systemd/example.service"), "[Unit]\n").unwrap();
        std::fs::write(
            root.join("packaging/completions/example.fish"),
            "complete -c example\n",
        )
        .unwrap();

        let profile = RepoProfile::from_root(&root);
        assert_eq!(profile.primary, "python");
        assert_eq!(
            profile.key(),
            "python+docs:sphinx+shell-completions+systemd-units+web-frontend:pnpm"
        );
        let keys = profile.recipe_keys();
        assert_eq!(
            keys.first().map(String::as_str),
            Some("python+docs:sphinx+shell-completions+systemd-units+web-frontend:pnpm")
        );
        assert_eq!(keys.last().map(String::as_str), Some("python"));
        assert_eq!(keys.len(), 16); // every subset of the four side tracks
        assert!(keys.contains(&"python+web-frontend:pnpm".to_string()));
        // A composition this project does not have never matches.
        assert!(!keys.contains(&"python+web-frontend:npm".to_string()));
        assert_eq!(
            profile.log_line(),
            "[profile] primary=python, side_tracks=[docs:sphinx, shell-completions, systemd-units, web-frontend:pnpm]"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_profile_reads_the_declared_frontend_package_manager() {
        let root = std::env::temp_dir().join(format!("git2pkg-pm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("frontend")).unwrap();
        std::fs::write(root.join("CMakeLists.txt"), "project(sample)\n").unwrap();
        std::fs::write(
            root.join("frontend/package.json"),
            "{\"packageManager\":\"yarn@4.2.2\"}",
        )
        .unwrap();

        let profile = RepoProfile::from_root(&root);
        assert_eq!(profile.primary, "cmake");
        assert_eq!(profile.key(), "cmake+web-frontend:yarn");
        assert_eq!(
            profile.log_line(),
            "[profile] primary=cmake, side_tracks=[web-frontend:yarn]"
        );

        // A repository without side tracks keeps the plain primary key.
        std::fs::remove_dir_all(root.join("frontend")).unwrap();
        let profile = RepoProfile::from_root(&root);
        assert_eq!(profile.key(), "cmake");
        assert_eq!(
            profile.log_line(),
            "[profile] primary=cmake, side_tracks=[]"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_signature_contains_no_project_or_url_information() {
        let root = std::env::temp_dir().join(format!("git2pkg-signature-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("deps")).unwrap();
        std::fs::write(root.join("CMakeLists.txt"), "project(sample)\n").unwrap();
        std::fs::write(root.join("deps/CMakeLists.txt"), "project(dep)\n").unwrap();
        std::fs::write(root.join("autogen.sh"), "#!/bin/sh\n").unwrap();
        std::fs::write(root.join(".gitmodules"), "[submodule \"x\"]\n").unwrap();
        std::fs::write(
            root.join("configure.ac"),
            "AC_INIT([sample],[1.0])\nIT_PROG_INTLTOOL\nPKG_CHECK_MODULES([GTK], [gtk+-3.0 >= 3.0])\n",
        )
        .unwrap();

        let signature = RepoSignature::from_root(&root, "arch");
        let key = signature.key();
        assert_eq!(signature.family, "arch");
        assert!(key.starts_with("arch|cmake|"), "{key}");
        for trait_name in ["autogen", "deps_dir", "intltool", "submodules"] {
            assert!(key.contains(trait_name), "{key}");
        }
        assert!(key.contains("gtk+-3.0"), "{key}");
        // No URL and no project text ends up in the key.
        assert!(!key.contains("http"), "{key}");
        assert!(!key.contains("sample"), "{key}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn declared_packages_from_subdirectories() {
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
    fn declared_modules_keep_the_find_package_spelling() {
        let root = std::env::temp_dir().join(format!("g2p-modules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("CMakeLists.txt"),
            "find_package(TBB REQUIRED)\nfind_package(tbb)\n# find_package(IGNORED)\n",
        )
        .unwrap();
        let modules = declared_cmake_modules(&root);
        assert_eq!(modules, vec!["TBB".to_string()], "{modules:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn declared_cmake_packages_are_translated() {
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
    fn cmake_flags_from_ci() {
        let root = std::env::temp_dir().join(format!("g2p-ci-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".github/workflows")).unwrap();
        std::fs::write(
            root.join(".github/workflows/linux.yml"),
            "jobs:\n  linux:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cmake -S . -B build -DUSE_GTK=3 -DSHARED=ON -DNINJA_CLANG_TIDY=1 -DCMAKE_COMPILE_WARNING_AS_ERROR=1\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".github/workflows/mac.yml"),
            "jobs:\n  mac:\n    runs-on: macos-latest\n    steps:\n      - run: cmake -DMAC_ONLY=1\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".github/workflows/clang_tidy.yml"),
            "jobs:\n  tidy:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cmake -DDEV_ONLY=1 -DSLIC3R_PCH=OFF -DBUILD_TESTS=ON\n",
        )
        .unwrap();
        let flags = ci_workflow_cmake_flags(&root);
        assert!(flags.contains(&"-DUSE_GTK=3".to_string()), "{flags:?}");
        assert!(flags.contains(&"-DSHARED=ON".to_string()), "{flags:?}");
        assert!(!flags.iter().any(|f| f.contains("DEV_ONLY")), "{flags:?}");
        assert!(!flags.iter().any(|f| f.contains("SLIC3R_PCH")), "{flags:?}");
        assert!(
            !flags.iter().any(|f| f.contains("BUILD_TESTS")),
            "{flags:?}"
        );
        assert!(!flags.iter().any(|f| f.contains("MAC_ONLY")), "{flags:?}");
        assert!(
            !flags.iter().any(|f| f.contains("NINJA_CLANG_TIDY")),
            "{flags:?}"
        );
        assert!(
            !flags
                .iter()
                .any(|f| f.contains("CMAKE_COMPILE_WARNING_AS_ERROR")),
            "{flags:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cmake_flags_from_build_scripts() {
        let root = std::env::temp_dir().join(format!("g2p-flags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("build_linux.sh"),
            "cmake -S . -B build -DUSE_GTK=3 -DSTATIC=ON \\\n  -DCMAKE_INSTALL_PREFIX=/usr -DVALUE=\"${NOPE}\" -DCOUNT=2 -DCMAKE_CXX_CLANG_TIDY=clang-tidy -DCMAKE_COMPILE_WARNING_AS_ERROR=1\n",
        )
        .unwrap();
        std::fs::write(root.join("README.txt"), "-DIGNORED=1").unwrap();
        let flags = build_script_cmake_flags(&root, "arch");
        assert!(flags.contains(&"-DUSE_GTK=3".to_string()), "{flags:?}");
        assert!(flags.contains(&"-DSTATIC=ON".to_string()), "{flags:?}");
        // As in the real project: a switch inside a variable assignment.
        std::fs::write(root.join("args.sh"), "BUILD_ARGS=\"-DUSE_TOOLKIT=3\"\n").unwrap();
        let flags = build_script_cmake_flags(&root, "arch");
        assert!(flags.contains(&"-DUSE_TOOLKIT=3".to_string()), "{flags:?}");
        assert!(flags.contains(&"-DCOUNT=2".to_string()), "{flags:?}");
        assert!(!flags.iter().any(|f| f.contains("CMAKE_INSTALL_PREFIX")));
        assert!(!flags.iter().any(|f| f.contains("CLANG_TIDY")), "{flags:?}");
        assert!(
            !flags
                .iter()
                .any(|f| f.contains("CMAKE_COMPILE_WARNING_AS_ERROR")),
            "{flags:?}"
        );
        assert!(!flags.iter().any(|f| f.contains("NOPE")));
        // Conflicting branches: the switch is not taken over at all.
        std::fs::write(
            root.join("other.sh"),
            "cmake -DTOGGLE=1\ncmake -DTOGGLE=0\n",
        )
        .unwrap();
        let flags = build_script_cmake_flags(&root, "arch");
        assert!(!flags.iter().any(|f| f.contains("TOGGLE")), "{flags:?}");
        // CamelCase platform names must act like separate words:
        // `BuildMac.sh` describes macOS and must not yield Linux flags.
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
        // Packaging/variant helper scripts name their own variants and
        // cross-compilation settings; they are not the project configuration.
        for (name, flag) in [
            (
                "create-appimage-cli.sh",
                "-DBUILD_CLI_VARIANT=ON -DRPI_EXAMPLE_FLAG=ON",
            ),
            (
                "create-embedded.sh",
                "-DBUILD_EMBEDDED_VARIANT=ON -DCMAKE_SYSTEM_NAME=Linux",
            ),
            (
                "package-bundle.sh",
                "-DBUILD_BUNDLE_VARIANT=ON -DCMAKE_INSTALL_RPATH=/opt/example",
            ),
        ] {
            fs::write(root.join(name), format!("cmake {flag}\n")).unwrap();
        }
        // Developer/release modes and case/loop arms are skipped; ordinary
        // build-configuration conditions still provide their flags.
        fs::write(
            root.join("conditional_extra.sh"),
            "if [[ -n \"${BUILD_TESTS}\" ]]; then\n  cmake -DTEST_FLAG=ON\nfi\n\
             if [[ -n \"${ORCA_UPDATER_SIG_KEY}\" ]]; then\n  cmake -DSIGN_FLAG=ON\nfi\n\
             case \"${RELEASE_MODE:-}\" in\n  ON) cmake -DRELEASE_ONLY=ON ;;\nesac\n\
             for variant in a b; do\n  cmake -DLOOP_FLAG=ON\ndone\n\
             if [[ -n \"${BUILD_DEPS}\" ]]; then\n  BUILD_ARGS=\"-DDEPS_FLAG=ON\"\nfi\n\
             if [[ -n \"${FOUND_GTK3_DEV}\" ]]; then\n  BUILD_ARGS=\"-DGTK_FLAG=3\"\nfi\n\
             if [[ -n \"${BUILD_DEBUG}\" ]]; then\n  BUILD_ARGS=\"-DDEBUG_FLAG=ON\"\nelse\n  BUILD_ARGS=\"-DRELEASE_DEFAULT=1\"\nfi\n\
             cmake -DUNCONDITIONAL_FLAG=ON\n",
        )
        .unwrap();
        let flags = build_script_cmake_flags(&root, "arch");
        assert!(flags.contains(&"-DUSE_GTK=3".to_string()), "{flags:?}");
        assert!(
            flags.contains(&"-DUNCONDITIONAL_FLAG=ON".to_string()),
            "{flags:?}"
        );
        assert!(flags.contains(&"-DDEPS_FLAG=ON".to_string()), "{flags:?}");
        assert!(flags.contains(&"-DGTK_FLAG=3".to_string()), "{flags:?}");
        assert!(
            flags.contains(&"-DRELEASE_DEFAULT=1".to_string()),
            "{flags:?}"
        );
        for conditional in [
            "TEST_FLAG",
            "SIGN_FLAG",
            "RELEASE_ONLY",
            "LOOP_FLAG",
            "DEBUG_FLAG",
        ] {
            assert!(
                !flags.iter().any(|f| f.contains(conditional)),
                "{conditional}: {flags:?}"
            );
        }
        assert!(
            !flags
                .iter()
                .any(|f| f.contains("VARIANT") || f.contains("RPI_EXAMPLE_FLAG")),
            "{flags:?}"
        );
        for blocked in [
            "CMAKE_SYSTEM_NAME",
            "CMAKE_INSTALL_RPATH",
            "CMAKE_BUILD_WITH_INSTALL_RPATH",
        ] {
            assert!(
                !flags.iter().any(|f| f.contains(blocked)),
                "{blocked}: {flags:?}"
            );
        }
        let _ = fs::remove_dir_all(root);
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
    fn fingerprint_is_generic_and_stable() {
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
    fn fingerprint_follows_real_detection() {
        let root = temp_root("mixed", &["CMakeLists.txt", "configure.ac", "configure"]);
        assert_eq!(detect_build_system(&root), BuildSystem::CMake);
        let fingerprint = ProjectFingerprint::from_root(&root);
        assert_eq!(fingerprint.build_system, "cmake");
        assert_eq!(fingerprint.signature, "cmake");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_cargo() {
        let root = temp_root("cargo", &["Cargo.toml", "Makefile"]);
        assert_eq!(detect_build_system(&root), BuildSystem::Cargo);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_component_workspace_does_not_hide_the_native_build() {
        let root = temp_root("component-ws", &["Cargo.toml", "Makefile"]);
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\n    \"rust/core\",\n    \"rust/ffi\",\n]\nresolver = \"3\"\n",
        )
        .unwrap();
        assert_eq!(detect_build_system(&root), BuildSystem::Make);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_rust_workspace_with_top_level_members_stays_cargo() {
        let root = temp_root("top-level-ws", &["Cargo.toml"]);
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\", \"core\"]\n",
        )
        .unwrap();
        assert_eq!(detect_build_system(&root), BuildSystem::Cargo);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_root_package_keeps_cargo_even_with_a_makefile() {
        let root = temp_root("root-package", &["Cargo.toml", "Makefile"]);
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"example-app\"\nversion = \"1.0.0\"\n",
        )
        .unwrap();
        assert_eq!(detect_build_system(&root), BuildSystem::Cargo);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detects_python_setup_py() {
        let root = temp_root("py-setup", &["setup.py"]);
        assert_eq!(detect_build_system(&root), BuildSystem::Python);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detects_autotools() {
        let root = temp_root("autotools", &["configure.ac", "Makefile.am"]);
        assert_eq!(detect_build_system(&root), BuildSystem::Autotools);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detects_cmake_and_meson() {
        let cmake = temp_root("cmake", &["CMakeLists.txt"]);
        assert_eq!(detect_build_system(&cmake), BuildSystem::CMake);
        fs::remove_dir_all(cmake).unwrap();

        let meson = temp_root("meson", &["meson.build"]);
        assert_eq!(detect_build_system(&meson), BuildSystem::Meson);
        fs::remove_dir_all(meson).unwrap();
    }

    #[test]
    fn detects_go_python_make() {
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
    fn detects_qmake_only_without_cmake() {
        let pro = temp_root("qmake", &["src.pro"]);
        assert_eq!(detect_build_system(&pro), BuildSystem::Qmake);
        fs::remove_dir_all(pro).unwrap();

        let both = temp_root("qmake-cmake", &["src.pro", "CMakeLists.txt"]);
        assert_eq!(detect_build_system(&both), BuildSystem::CMake);
        fs::remove_dir_all(both).unwrap();
    }

    #[test]
    fn nested_cmake_behind_a_release_makefile_is_detected() {
        let root = temp_root(
            "nested-cmake",
            &["Makefile", "src/CMakeLists.txt", "src/main.cpp"],
        );
        fs::write(
            root.join("Makefile"),
            ".PHONY: release\nrelease:\n\t./debian/release.sh repo\n",
        )
        .unwrap();
        fs::write(
            root.join("src/CMakeLists.txt"),
            "project(example-app LANGUAGES CXX)\nfind_package(Qt6 REQUIRED)\n",
        )
        .unwrap();
        assert_eq!(detect_build_system(&root), BuildSystem::CMake);
        assert_eq!(cmake_source_dir(&root), Some("src"));
        assert_eq!(cmake_manifest(&root), root.join("src/CMakeLists.txt"));
        let fingerprint = ProjectFingerprint::from_root(&root);
        assert_eq!(fingerprint.build_system, "cmake");
        assert!(
            fingerprint.signature.starts_with("cmake+"),
            "{}",
            fingerprint.signature
        );
        assert!(fingerprint.features.contains(&"qt".to_string()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_real_makefile_still_wins_over_nested_cmake() {
        let root = temp_root(
            "real-make-nested-cmake",
            &["Makefile", "src/CMakeLists.txt"],
        );
        fs::write(
            root.join("Makefile"),
            "all:\n\t$(CC) -o example-app src/main.c\n",
        )
        .unwrap();
        assert_eq!(detect_build_system(&root), BuildSystem::Make);
        assert_eq!(cmake_source_dir(&root), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detects_deps_cmake() {
        let root = temp_root("deps", &["CMakeLists.txt", "deps/CMakeLists.txt"]);
        assert!(has_local_deps(&root));
        fs::remove_dir_all(root).unwrap();

        let third = temp_root("third", &["CMakeLists.txt", "third_party/CMakeLists.txt"]);
        assert!(has_local_deps(&third));
        fs::remove_dir_all(third).unwrap();
    }

    #[test]
    fn build_scripts_are_chosen_by_target_distro() {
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
    fn unknown_without_markers() {
        let root = temp_root("none", &["README.md"]);
        assert_eq!(detect_build_system(&root), BuildSystem::Unknown);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn script_names_are_matched_by_word() {
        let words = |stem: &str| words_with_pairs(&script_stem_tokens(stem));
        let foreign = |stem: &str| {
            words(stem)
                .iter()
                .any(|word| word_matches(word, FOREIGN_OS_TOKENS))
        };
        for stem in ["build_window", "build-machine", "build_iostream"] {
            assert!(!foreign(stem), "{stem}");
        }
        for stem in ["build_win32", "build-win64", "BuildMacOS", "build_mingw64"] {
            assert!(foreign(stem), "{stem}");
        }
        assert!(!names_other_family(&words("research_build"), "debian"));
        assert!(!names_other_family(&words("build_archive"), "debian"));
        assert!(names_other_family(&words("build_arch"), "debian"));
        assert!(names_other_family(&words("BuildCentOS"), "debian"));
        assert!(names_other_family(&words("buildubuntu24"), "arch"));
    }

    #[test]
    fn ci_flags_survive_a_full_set_of_script_flags() {
        let root = std::env::temp_dir().join(format!("git2pkg-flag-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".github/workflows")).unwrap();
        let script: String = (0..14).map(|i| format!("-DSCRIPT_{i}=1 ")).collect();
        std::fs::write(root.join("build.sh"), format!("cmake {script}\n")).unwrap();
        std::fs::write(
            root.join(".github/workflows/ci.yml"),
            "run: cmake -DFROM_CI=1\n",
        )
        .unwrap();
        let flags = project_cmake_flags(&root, "arch");
        assert!(flags.contains(&"-DFROM_CI=1".to_string()), "{flags:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
