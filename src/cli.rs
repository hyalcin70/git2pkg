//! Headless mode:
//! `git2pkg --cli <url> [--format=package|binary] [--target=auto|arch|debian|fedora|opensuse]`.

use crate::core::container::{
    default_output_dir, detect_engine, is_supported_url, run_build, BuildConfig, BuildEvent,
    TargetFormat,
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

/// Deletes the learned mapping file and confirms it on the command line.
pub fn reset_learning() {
    let path = MappingStore::mappings_path();
    if MappingStore::reset() {
        say(&format!("Learned mappings removed: {}", path.display()));
    } else {
        say(&format!(
            "No learned mappings to remove: {}",
            path.display()
        ));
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

/// Writes each line to the run log as long as the workspace is known.
/// Before that it is buffered so the first messages are not lost.
fn record_line(log: &mut Option<std::fs::File>, pending: &mut Vec<String>, line: &str) {
    match log {
        Some(file) => {
            let _ = writeln!(file, "{line}");
        }
        None => {
            if pending.len() < 5000 {
                pending.push(line.to_string());
            }
        }
    }
}

/// Opens `builds/<id>/build.log` and writes the buffered lines into it.
fn open_build_log(path: &Path, pending: &mut Vec<String>) -> Option<std::fs::File> {
    let mut file = std::fs::File::create(path.join("build.log")).ok()?;
    for line in pending.drain(..) {
        let _ = writeln!(file, "{line}");
    }
    Some(file)
}

pub fn run_cli(url: &str) {
    // `is_supported_url` checks the trimmed form; without trimming the
    // whitespace would end up in the clone command.
    let url = url.trim();
    if !is_supported_url(url) {
        say_err(&format!(
            "Unsupported repository '{url}'. Please pass an http:// or https:// address."
        ));
        std::process::exit(2);
    }
    let _ = MappingStore::load();
    let language = Language::detect();
    let texts = Texts::new(language);

    // `--target=family` or `--target=family:tag` (e.g. `ubuntu:24.04`).
    let (target_distro, target_image) = match std::env::args()
        .find_map(|arg| arg.strip_prefix("--target=").map(str::to_string))
    {
        Some(raw) => match crate::core::distro::parse_target(&raw) {
            Some(parsed) => parsed,
            None => {
                say_err(&format!(
                    "Unknown target '{raw}'. Allowed: auto, arch, debian, fedora, opensuse or an image such as debian:13 / ubuntu:24.04."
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

    // Ctrl-C sets the same flag as cancel in the GUI. The watcher in the
    // build stops the container so nothing is left behind after the signal.
    let cancel_flag = Arc::new(AtomicBool::new(false));
    if let Err(error) = ctrlc::set_handler({
        let cancel_flag = cancel_flag.clone();
        move || cancel_flag.store(true, Ordering::Relaxed)
    }) {
        say_err(&format!(
            "git2pkg: could not install the SIGINT handler: {error}"
        ));
    }
    let config = BuildConfig {
        url: url.to_string(),
        git_ref,
        target,
        target_distro,
        target_image,
        drop_cmake_config: None,
        jobs: None,
        distro: detect_distro(),
        engine: detect_engine(),
        output_dir: default_output_dir(),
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
        workspace: None,
        cancel_flag,
        container_id: std::sync::Arc::new(std::sync::Mutex::new(None)),
    };

    let header = texts.cli_header(config.engine.label(), &config.distro.name);
    say(&header);

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || run_build(config, tx));

    let mut build_log: Option<std::fs::File> = None;
    let mut pending: Vec<String> = vec![header];
    for event in rx {
        match event {
            BuildEvent::Step(step) => {
                let line = format!("==> {step}");
                say(&line);
                record_line(&mut build_log, &mut pending, &line);
            }
            BuildEvent::Log(line) => {
                say(&line);
                record_line(&mut build_log, &mut pending, &line);
            }
            BuildEvent::Finished(outcome) => {
                let done = texts.cli_done();
                say(done);
                record_line(&mut build_log, &mut pending, done);
                for artifact in &outcome.artifacts {
                    let line = format!("    {}", artifact.to_string_lossy());
                    say(&line);
                    record_line(&mut build_log, &mut pending, &line);
                }
                let install = texts.cli_install(&outcome.install_command);
                say(&install);
                record_line(&mut build_log, &mut pending, &install);
                return;
            }
            BuildEvent::Failed(error) => {
                let line = texts.cli_failed(&error);
                say_err(&line);
                record_line(&mut build_log, &mut pending, &line);
                std::process::exit(1);
            }
            BuildEvent::ContainerStarted(id) => {
                let line = format!("==> {id}");
                say(&line);
                record_line(&mut build_log, &mut pending, &line);
            }
            BuildEvent::Workspace(path) => {
                build_log = open_build_log(&path, &mut pending);
            }
            BuildEvent::Cancelled => {
                let line = "[warn] build cancelled by the user.";
                say_err(line);
                record_line(&mut build_log, &mut pending, line);
                std::process::exit(130);
            }
        }
    }
    // If the channel ends without a completion message, the build thread died.
    // Without this branch that would be a silent success with status 0.
    let line = "[err] build thread ended unexpectedly without a result";
    say_err(line);
    record_line(&mut build_log, &mut pending, line);
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
        let mut pending = vec!["first line".to_string(), "second line".to_string()];
        let file = open_build_log(&dir, &mut pending);
        assert!(file.is_some());
        drop(file);
        assert!(pending.is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.join("build.log")).unwrap(),
            "first line\nsecond line\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
