//! Headless-Modus: `git2pkg --cli <url> [--format=package|binary] [--target=auto|arch|debian|fedora|opensuse]`.

use crate::core::container::{
    default_output_dir, detect_engine, is_supported_url, run_build, BuildConfig, BuildEvent,
    TargetFormat,
};
use crate::core::distro::{detect_distro, TargetDistro};
use crate::core::resolver::MappingStore;
use crate::gui::i18n::{Language, Texts};
use crate::say;
use crate::say_err;
use std::sync::mpsc;

/// Loescht die gelernte Zuordnungsdatei und bestaetigt das auf der Kommandozeile.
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

/// Zeigt die gelernten, verifizierten Abhängigkeits-Zuordnungen.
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

pub fn run_cli(url: &str) {
    if !is_supported_url(url) {
        say_err(&format!(
            "Unsupported repository '{url}'. Please pass an http:// or https:// address."
        ));
        std::process::exit(2);
    }
    let _ = MappingStore::load();
    let language = Language::detect();
    let texts = Texts::new(language);

    // `--target=familie` oder `--target=familie:tag` (z. B. `ubuntu:24.04`).
    let (target_distro, target_image) = match std::env::args()
        .find_map(|arg| arg.strip_prefix("--target=").map(str::to_string))
    {
        Some(raw) => match crate::core::distro::parse_target(&raw) {
            Some(parsed) => parsed,
            None => {
                eprintln!(
                    "Unknown target '{raw}'. Allowed: auto, arch, debian, fedora, opensuse or an image such as debian:13 / ubuntu:24.04."
                );
                std::process::exit(2);
            }
        },
        None => (TargetDistro::Auto, None),
    };
    let target = std::env::args()
        .find_map(|arg| arg.strip_prefix("--format=").map(TargetFormat::from_key))
        .unwrap_or_else(|| {
            if std::env::args().any(|arg| arg == "--binary") {
                TargetFormat::StandaloneBinary
            } else {
                TargetFormat::NativePackage
            }
        });

    let config = BuildConfig {
        url: url.to_string(),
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
        cancel_flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        container_id: std::sync::Arc::new(std::sync::Mutex::new(None)),
    };

    println!(
        "{}",
        texts.cli_header(config.engine.label(), &config.distro.name)
    );

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || run_build(config, tx));

    for event in rx {
        match event {
            BuildEvent::Step(step) => say(&format!("==> {step}")),
            BuildEvent::Log(line) => say(&line),
            BuildEvent::Finished(outcome) => {
                say(texts.cli_done());
                for artifact in &outcome.artifacts {
                    say(&format!("    {}", artifact.to_string_lossy()));
                }
                say(&texts.cli_install(&outcome.install_command));
                return;
            }
            BuildEvent::Failed(error) => {
                say_err(&texts.cli_failed(&error));
                std::process::exit(1);
            }
            BuildEvent::ContainerStarted(id) => say(&format!("==> {id}")),
            BuildEvent::Workspace(_) => {}
            BuildEvent::Cancelled => {
                say_err("[warn] build cancelled by the user.");
                std::process::exit(130);
            }
        }
    }
}
