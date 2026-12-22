mod cli;
mod core;
mod gui;

use std::env;

/// Embedded program icon for title bar, task bar and Alt-Tab.
fn app_icon() -> Option<egui::IconData> {
    const ICON: &[u8] = include_bytes!("../assets/app_icon.png");
    let image = image::load_from_memory(ICON).ok()?.to_rgba8();
    let (width, height) = image.dimensions();
    Some(egui::IconData {
        rgba: image.into_raw(),
        width,
        height,
    })
}

/// Writes to stdout without panicking on a closed pipe
/// (`git2pkg --help | head` closes the reader after the first line).
pub fn say(text: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stdout(), "{text}");
}

/// Like [`say`], but on stderr.
pub fn say_err(text: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{text}");
}

fn print_usage() {
    say("git2pkg - isolated package builder from Git repositories");
    say("");
    say("Usage:");
    say("  git2pkg                         Start the graphical interface");
    say("  git2pkg --cli <URL> [options]   Build without the GUI");
    say("");
    say("CLI options:");
    say("  --format=package|binary         Package type (default: package)");
    say("  --target=auto|arch|debian|ubuntu|fedora|opensuse");
    say("                                  Target distribution (default: auto)");
    say("  --target=<family>:<tag>         Specific release, e.g. debian:13 or");
    say("                                  ubuntu:24.04 (uses that image)");
    say("  --ref=<tag|branch|commit>       Build a specific Git ref (default: HEAD)");
    say("  --tag=<tag>                     Alias for --ref");
    say("  --binary                        Alias for --format=binary");
    say("  --define=KEY=VALUE              Experimental CMake/Meson build option");
    say("                                  (repeatable)");
    say("  --feature=NAME                  Experimental Cargo feature (repeatable)");
    say("  --without-frontend              Skip src-ui/frontend in Python builds");
    say("  --require-signature             Refuse the build unless Git verifies a");
    say("                                  signature with a trusted key");
    say("  --isolated-source               Build from a git archive of the verified");
    say("                                  commit (no .git, hooks or local config)");
    say("  --preflight                     Check declared versions and exit");
    say("  --explain-learning              Show learned dependency mappings and exit");
    say("  --reset-learning                Delete learned mappings and exit");
    say("  --export-learning <file.json>   Write the generic learned rules to a file and exit");
    say("  --import-learning <file.json>   Merge a shared rule file into the local store and exit");
    say("  -V, --version                   Show the version");
    say("  -h, --help                      Show this help");
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = env::args().collect();
    if args
        .iter()
        .skip(1)
        .any(|arg| arg == "-V" || arg == "--version")
    {
        say(&format!("git2pkg {}", env!("CARGO_PKG_VERSION")));
        return Ok(());
    }
    if args
        .iter()
        .skip(1)
        .any(|arg| arg == "-h" || arg == "--help")
    {
        print_usage();
        return Ok(());
    }
    if args.iter().skip(1).any(|arg| arg == "--explain-learning") {
        cli::explain_learning();
        return Ok(());
    }
    for (flag, action) in [
        (
            "--export-learning",
            cli::export_learning as fn(&std::path::Path),
        ),
        (
            "--import-learning",
            cli::import_learning as fn(&std::path::Path),
        ),
    ] {
        let Some(index) = args
            .iter()
            .position(|arg| arg == flag || arg.starts_with(&format!("{flag}=")))
        else {
            continue;
        };
        let path = args[index]
            .strip_prefix(&format!("{flag}="))
            .map(str::to_string)
            .or_else(|| {
                args.get(index + 1)
                    .filter(|value| !value.starts_with('-'))
                    .cloned()
            });
        let Some(path) = path.filter(|value| !value.trim().is_empty()) else {
            say_err(&format!("git2pkg: {flag} requires a file path"));
            print_usage();
            std::process::exit(2);
        };
        action(std::path::Path::new(&path));
        return Ok(());
    }
    if args.iter().skip(1).any(|arg| arg == "--reset-learning") {
        cli::reset_learning();
        return Ok(());
    }
    // `--cli` must not only be allowed in first position: `--target=... --cli URL`
    // is a valid input. A usage error exits with status 2 so that
    // scripts can distinguish it from a successful GUI start.
    if let Some(index) = args
        .iter()
        .position(|arg| arg == "--cli" || arg.starts_with("--cli="))
    {
        let url = args[index]
            .strip_prefix("--cli=")
            .map(str::to_string)
            .or_else(|| {
                args.get(index + 1)
                    .filter(|value| !value.starts_with('-'))
                    .cloned()
            });
        let Some(url) = url.filter(|value| !value.trim().is_empty()) else {
            say_err("git2pkg: --cli requires a repository URL");
            print_usage();
            std::process::exit(2);
        };
        cli::run_cli(&url);
        return Ok(());
    }

    let viewport = egui::ViewportBuilder::default()
        // App ID = name of the desktop file: this way the task bar associates the
        // window with the application and shows the correct icon instead of a fallback.
        .with_app_id("git2pkg")
        .with_inner_size([1145.0, 780.0])
        .with_min_inner_size([785.0, 520.0])
        .with_title(format!("git2pkg v{}", env!("CARGO_PKG_VERSION")));
    let viewport = match app_icon() {
        Some(icon) => viewport.with_icon(icon),
        None => viewport,
    };

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "git2pkg",
        options,
        Box::new(|cc| {
            gui::fonts::install(&cc.egui_ctx);
            Ok(Box::new(gui::app::Git2PkgApp::new()))
        }),
    )
}
