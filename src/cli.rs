//! Headless mode:
//! `git2pkg --cli <url> [--format=package|binary] [--target=auto|arch|debian|fedora|opensuse]`.

use crate::core::container::{
    default_output_dir, detect_engine, is_supported_url, run_build, run_preflight, BuildConfig,
    BuildEvent, TargetFormat,
};
use crate::core::distro::{detect_distro, TargetDistro};
use crate::core::resolver::MappingStore;
use crate::gui::i18n::{Language, Texts};
use crate::say;
use crate::say_err;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;

/// A `KEY=VALUE` definition for CMake/Meson. Only plain tokens are accepted;
/// the value ends up in an environment variable and in a shell command.
fn valid_define(define: &str) -> bool {
    let Some((name, value)) = define.split_once('=') else {
        return false;
    };
    let valid_name = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let valid_value = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-/:,".contains(c));
    valid_name && valid_value
}

fn valid_feature(feature: &str) -> bool {
    !feature.is_empty()
        && !feature.starts_with(|c: char| c.is_ascii_digit() || c == '-')
        && feature
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Deletes the learned mapping file and confirms it on the command line.
pub fn reset_learning() {
    let path = MappingStore::mappings_path();
    match MappingStore::reset() {
        Ok(true) => say(&format!("Learned mappings removed: {}", path.display())),
        Ok(false) => say(&format!(
            "No learned mappings to remove: {}",
            path.display()
        )),
        Err(error) => {
            say_err(&format!("Could not remove learned mappings: {error}"));
            std::process::exit(1);
        }
    }
}

/// Shows the learned, verified dependency mappings.
pub fn explain_learning() {
    let store = MappingStore::load();
    let entries = store.explained_dependencies();
    if entries.is_empty() {
        say("No learned dependency mappings yet.");
        return;
    }
    say(&format!("Learned dependency mappings ({}):", entries.len()));
    for line in entries {
        say(&format!("  {}", line));
    }
}

/// Writes the run to `builds/<id>/git2pkg-build-<repo>-1.log` once the
/// workspace is known.
///
/// A failure is reported once on stderr instead of silently truncating the
/// log: beta testers send this file in bug reports.
#[derive(Default)]
struct BuildLog {
    file: Option<std::fs::File>,
    pending: Vec<String>,
    warned: bool,
    /// Complete run log written by the engine; it already starts at line one.
    run_log: Option<std::path::PathBuf>,
}

impl Drop for BuildLog {
    fn drop(&mut self) {
        if let Some(path) = self.run_log.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl BuildLog {
    /// Maximum number of lines buffered before the workspace exists.
    const MAX_PENDING: usize = 5000;

    fn push(&mut self, line: &str) {
        if let Some(file) = self.file.as_mut() {
            if let Err(error) = writeln!(file, "{line}") {
                self.warn(format_args!("cannot write the build log: {error}"));
            }
            return;
        }
        if self.pending.len() < Self::MAX_PENDING {
            self.pending.push(line.to_string());
        } else {
            self.warn(format_args!(
                "build log buffer is full, further lines are dropped until the workspace exists"
            ));
        }
    }

    /// Opens the run log in the workspace and writes the buffered lines into it.
    fn attach(&mut self, path: &Path, url: &str) {
        let target = path.join(format!(
            "git2pkg-build-{}-1.log",
            crate::core::container::repository_slug(url)
        ));
        // The engine wrote every line into its own run log from the first
        // message on. Copying that file is more complete than the buffered
        // view; later lines are appended below.
        let copied = self
            .run_log
            .as_ref()
            .filter(|path| path.is_file())
            .and_then(|path| std::fs::copy(path, &target).ok())
            .is_some();
        let mut file = match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&target)
        {
            Ok(file) => file,
            Err(error) => {
                self.warn(format_args!(
                    "cannot create {}: {error}; the run is not logged to a file",
                    target.display()
                ));
                return;
            }
        };
        if !copied {
            let pending = std::mem::take(&mut self.pending);
            for line in pending {
                if let Err(error) = writeln!(file, "{line}") {
                    self.warn(format_args!("cannot write the build log: {error}"));
                    break;
                }
            }
        } else {
            self.pending.clear();
        }
        self.file = Some(file);
    }

    fn warn(&mut self, message: std::fmt::Arguments<'_>) {
        if !self.warned {
            self.warned = true;
            say_err(&format!("[warn] {message}"));
        }
    }
}

/// Writes the generic rule knowledge to a file for sharing.
pub fn export_learning(path: &Path) {
    let store = MappingStore::load();
    let result = store
        .export_portable_rules()
        .and_then(|text| std::fs::write(path, text).map_err(|error| error.to_string()));
    match result {
        Ok(()) => say(&format!("Rules exported: {}", path.display())),
        Err(error) => {
            say_err(&format!("Export failed: {error}"));
            std::process::exit(1);
        }
    }
}

/// Merges a portable rule file into the local store.
pub fn import_learning(path: &Path) {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            say_err(&format!("Cannot read {}: {error}", path.display()));
            std::process::exit(1);
        }
    };
    let mut store = MappingStore::load();
    match store.import_portable_rules(&text) {
        Ok(summary) => say(&format!(
            "Rules imported: {} new, {} already present, {} rejected",
            summary.imported, summary.skipped_existing, summary.rejected
        )),
        Err(error) => {
            say_err(&format!("Import failed: {error}"));
            std::process::exit(1);
        }
    }
}

pub fn run_cli(url: &str) {
    // Keep the cache bounded before a long run starts.
    let cleanup = crate::core::container::auto_clean_cache();
    if !cleanup.is_empty() {
        say(&cleanup.message());
    }
    // Load the learning store first: an engine update migrates it once, and the
    // note belongs in the log even when the URL is rejected right after.
    let mut store = MappingStore::load();
    if let Some(note) = store.take_migration_note() {
        say(&note);
    }

    // `is_supported_url` checks the trimmed form; without trimming the
    // whitespace would end up in the clone command.
    let url = url.trim();
    if !is_supported_url(url) {
        say_err(&format!(
            "Unsupported repository '{url}'. Please pass an http:// or https:// address."
        ));
        std::process::exit(2);
    }
    // Build logs are English technical diagnostics for bug reports, whatever
    // the desktop language is. The GUI keeps `Language::detect()`.
    let language = Language::En;
    let texts = Texts::new(language);

    // `--target=family` or `--target=family:tag` (e.g. `ubuntu:24.04`).
    let (target_distro, target_image) = match std::env::args()
        .find_map(|arg| arg.strip_prefix("--target=").map(str::to_string))
    {
        Some(raw) => match crate::core::distro::parse_target(&raw) {
            Some(parsed) => parsed,
            None => {
                say_err(&format!(
                    "Unknown target '{raw}'. Allowed: auto, arch, debian, ubuntu, fedora, opensuse or an image such as debian:13 / ubuntu:24.04."
                ));
                std::process::exit(2);
            }
        },
        None => (TargetDistro::Auto, None),
    };
    let git_ref = std::env::args().find_map(|arg| {
        arg.strip_prefix("--ref=")
            .or_else(|| arg.strip_prefix("--tag="))
            .map(str::to_string)
    });
    if let Some(reference) = &git_ref {
        if !crate::core::container::is_valid_git_ref(reference) {
            say_err(&format!("Invalid Git ref '{reference}'."));
            std::process::exit(2);
        }
    }
    let target =
        match std::env::args().find_map(|arg| arg.strip_prefix("--format=").map(str::to_string)) {
            Some(raw) => match raw.to_ascii_lowercase().as_str() {
                "package" | "native" | "binary" | "standalone" => TargetFormat::from_key(&raw),
                _ => {
                    say_err(&format!(
                        "Unknown format '{raw}'. Allowed: package, native, binary or standalone."
                    ));
                    std::process::exit(2);
                }
            },
            None => {
                if std::env::args().any(|arg| arg == "--binary") {
                    TargetFormat::StandaloneBinary
                } else {
                    TargetFormat::NativePackage
                }
            }
        };

    // Experimental: explicit build options. The main program keeps its
    // deterministic defaults; these are only an opt-in prototype.
    let defines: Vec<String> = std::env::args()
        .filter_map(|arg| arg.strip_prefix("--define=").map(str::to_string))
        .collect();
    for define in &defines {
        if !valid_define(define) {
            say_err(&format!(
                "Invalid --define value '{define}'. Expected KEY=VALUE."
            ));
            std::process::exit(2);
        }
    }
    let features: Vec<String> = std::env::args()
        .filter_map(|arg| arg.strip_prefix("--feature=").map(str::to_string))
        .collect();
    for feature in &features {
        if !valid_feature(feature) {
            say_err(&format!("Invalid --feature value '{feature}'."));
            std::process::exit(2);
        }
    }
    let without_frontend = std::env::args().any(|arg| arg == "--without-frontend");
    let mut extra_env: Vec<String> = Vec::new();
    if !defines.is_empty() {
        let flags: Vec<String> = defines.iter().map(|define| format!("-D{define}")).collect();
        extra_env.push(format!("G2P_DEFINES={}", flags.join(" ")));
    }
    if without_frontend {
        extra_env.push("G2P_SKIP_FRONTEND=1".to_string());
    }
    let cargo_features = if features.is_empty() {
        String::new()
    } else {
        format!("--features {}", features.join(","))
    };

    // Ctrl-C sets the same flag as cancel in the GUI. The watcher in the
    // build stops the container so nothing is left behind after the signal.
    let cancel_flag = Arc::new(AtomicBool::new(false));
    if let Err(error) = ctrlc::set_handler({
        let cancel_flag = cancel_flag.clone();
        move || {
            cancel_flag.store(true, Ordering::Relaxed);
            // A repository clone has no container to stop; the worker would
            // otherwise wait for it before it could notice the cancel.
            crate::core::container::abort_host_commands();
        }
    }) {
        say_err(&format!(
            "git2pkg: could not install the SIGINT handler: {error}"
        ));
    }
    let require_signature = std::env::args().any(|arg| arg == "--require-signature");
    let isolated_source = std::env::args().any(|arg| arg == "--isolated-source");
    let Some(output_dir) = default_output_dir() else {
        say_err(
            "git2pkg: HOME is not set or not an absolute path - cannot choose the output folder.",
        );
        std::process::exit(2);
    };
    let mut config = BuildConfig {
        url: url.to_string(),
        git_ref,
        target,
        target_distro,
        target_image,
        drop_cmake_config: None,
        jobs: None,
        cargo_features,
        distro: detect_distro(),
        engine: match detect_engine() {
            Some(engine) => engine,
            None => {
                say_err(
                    "git2pkg: no container engine found. Install podman or docker and try again.",
                );
                std::process::exit(2);
            }
        },
        output_dir,
        language,
        strategy: crate::core::container::BuildStrategy::Default,
        repo_script: None,
        cmake_compat: false,
        cstdint_fix: false,
        submodule_fix: false,
        rustup_fix: false,
        newer_gxx: false,
        skip_deps: false,
        include_dirs: Vec::new(),
        extra_env,
        preinstall: Vec::new(),
        preinstall_target: None,
        require_signature,
        isolated_source,
        workspace: None,
        cancel_flag,
        container_id: std::sync::Arc::new(std::sync::Mutex::new(None)),
    };

    if std::env::args().any(|arg| arg == "--preflight") {
        match run_preflight(&mut config) {
            Ok(report) => {
                for line in &report.lines {
                    say(line);
                }
                std::process::exit(if report.ok { 0 } else { 3 });
            }
            Err(error) => {
                say_err(&format!("Preflight failed: {error}"));
                std::process::exit(2);
            }
        }
    }

    let header = texts.cli_header(config.engine.label(), &config.distro.name);
    say(&header);

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || run_build(config, tx));

    let mut build_log = BuildLog::default();
    build_log.push(&header);
    for event in rx {
        match event {
            BuildEvent::Step(step) => {
                let line = format!("==> {step}");
                say(&line);
                build_log.push(&line);
            }
            BuildEvent::Log(line) => {
                say(&line);
                build_log.push(&line);
            }
            BuildEvent::Finished(outcome) => {
                let done = texts.cli_done();
                say(done);
                build_log.push(done);
                for artifact in &outcome.artifacts {
                    let line = format!("    {}", artifact.to_string_lossy());
                    say(&line);
                    build_log.push(&line);
                }
                let install = texts.cli_install(&outcome.install_command);
                say(&install);
                build_log.push(&install);
                return;
            }
            BuildEvent::Failed(error) => {
                let line = texts.cli_failed(&error);
                say_err(&line);
                build_log.push(&line);
                std::process::exit(1);
            }
            BuildEvent::ContainerStarted(id) => {
                let line = format!("==> {id}");
                say(&line);
                build_log.push(&line);
            }
            BuildEvent::Workspace(path) => {
                build_log.attach(&path, url);
            }
            BuildEvent::LogFile(path) => {
                build_log.run_log = Some(path);
            }
            // One CLI run keeps the verified packages itself; only a GUI retry
            // starts a new run and needs the list.
            BuildEvent::ResolvedPackages { .. } => {}
            BuildEvent::Cancelled => {
                let line = "[warn] build cancelled by the user.";
                say_err(line);
                build_log.push(line);
                std::process::exit(130);
            }
        }
    }
    // If the channel ends without a completion message, the build thread died.
    // Without this branch that would be a silent success with status 0.
    let line = "[err] build thread ended unexpectedly without a result";
    say_err(line);
    build_log.push(line);
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn build_option_values_are_validated() {
        assert!(valid_define("FOO=ON"));
        assert!(valid_define("EXAMPLE_DIR=/usr/local"));
        assert!(!valid_define("FOO"));
        assert!(!valid_define("1FOO=ON"));
        assert!(!valid_define("FOO=$(id)"));
        assert!(valid_feature("sqlite"));
        assert!(valid_feature("web-vault"));
        assert!(!valid_feature("sqlite,postgres"));
        assert!(!valid_feature("--all-features"));
    }

    #[test]
    fn run_log_writes_buffered_lines() {
        let dir = std::env::temp_dir().join(format!(
            "git2pkg-buildlog-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut log = BuildLog::default();
        log.push("first line");
        log.push("second line");
        assert!(log.file.is_none());
        assert_eq!(log.pending.len(), 2);
        log.attach(&dir, "https://example.invalid/sample-tool.git");
        assert!(log.pending.is_empty());
        drop(log);
        assert_eq!(
            std::fs::read_to_string(dir.join("git2pkg-build-sample-tool-1.log")).unwrap(),
            "first line\nsecond line\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_log_copy_keeps_the_beginning_of_the_build() {
        let dir = std::env::temp_dir().join(format!(
            "git2pkg-buildlog-copy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let run_log = dir.join("run.log");
        fs::write(&run_log, "first line\nsecond line\n").unwrap();
        let mut log = BuildLog::default();
        log.run_log = Some(run_log);
        // The view may already have dropped or duplicated lines; the complete
        // run log wins.
        log.push("second line");
        log.attach(&dir, "https://example.invalid/sample-tool.git");
        log.push("appended after the workspace exists");
        drop(log);
        let saved = std::fs::read_to_string(dir.join("git2pkg-build-sample-tool-1.log")).unwrap();
        assert_eq!(
            saved,
            "first line\nsecond line\nappended after the workspace exists\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
