//! eframe/egui interface with system theme, language selection, engine selection
//! and German/English/Turkish/Spanish/French internationalization.

use crate::core::container::{
    cached_repo_has_build_script, cached_repo_has_local_dependencies, cleanup_all_builds_with,
    cleanup_all_cache_with, container_engine_available, container_engine_installed,
    default_output_dir, detect_build_options, detect_engine, directory_size, human_size,
    next_untried_strategy, remove_repo_cache, repo_cache_path, repository_slug, run_build,
    run_preflight, BuildConfig, BuildEvent, BuildOption, BuildOptionKind, BuildOptionScan,
    BuildOutcome, BuildStrategy, ContainerEngine, TargetFormat,
};
use crate::core::detector::BuildSystem;
use crate::core::distro::{detect_distro, DistroFamily, DistroInfo, TargetDistro};
use crate::core::resolver::MappingStore;
use crate::gui::i18n::{Language, Texts, ThemeMode};
use crate::gui::settings::GuiSettings;
use arboard::GetExtLinux;
#[cfg(target_os = "linux")]
use arboard::{LinuxClipboardKind, SetExtLinux};
use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Embedded creator logo (PNG 600x160). This keeps the binary
/// fully self-contained and requires no external image file.
const CREATOR_LOGO: &[u8] = include_bytes!("../../assets/ui/creator_logo.png");
/// Embedded program icon (256x256, transparent border).
const APP_ICON: &[u8] = include_bytes!("../../assets/app_icon.png");
/// Embedded "Made for Linux" badge for the status bar.
const LINUX_BADGE: &[u8] = include_bytes!("../../assets/ui/made_for_linux.png");

/// Clone cache of one repository together with its measured size. The size is
/// measured in a worker thread, so a large tree never blocks the UI.
struct RepoCacheInfo {
    url: String,
    path: PathBuf,
    size: Arc<Mutex<Option<u64>>>,
}

/// Options detected from the project manifests, shown in a popup before the
/// build starts. Nothing is preselected beyond the project defaults.
struct OptionDialog {
    url: String,
    strategy: BuildStrategy,
    options: Vec<BuildOption>,
    loading: bool,
    error: Option<String>,
    extra_defines: String,
    without_frontend: bool,
    build_system: BuildSystem,
    python_frontend: bool,
    /// The manual fallback is hidden until the user asks for it.
    show_extra: bool,
    /// Start the build directly when the detection found nothing to choose.
    auto_start: bool,
}

/// True when the build options popup has anything to offer: declared options,
/// the Python frontend switch, or the manual KEY=VALUE field for CMake/Meson.
fn option_dialog_needs_ui(
    build_system: &BuildSystem,
    options_empty: bool,
    python_frontend: bool,
) -> bool {
    !options_empty
        || python_frontend
        || matches!(
            build_system,
            BuildSystem::CMake | BuildSystem::Meson | BuildSystem::Unknown
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EngineMode {
    Auto,
    Podman,
    Docker,
}

impl EngineMode {
    const ALL: [EngineMode; 3] = [EngineMode::Auto, EngineMode::Podman, EngineMode::Docker];

    fn label(self) -> &'static str {
        match self {
            EngineMode::Auto => "Auto",
            EngineMode::Podman => "Podman",
            EngineMode::Docker => "Docker",
        }
    }

    /// `Auto` prefers Podman if both engines are installed. `None` means no
    /// engine is installed at all.
    fn resolve(self) -> Option<ContainerEngine> {
        match self {
            EngineMode::Auto => detect_engine(),
            EngineMode::Podman => Some(ContainerEngine::Podman),
            EngineMode::Docker => Some(ContainerEngine::Docker),
        }
    }
}

pub struct Git2PkgApp {
    url: String,
    target: TargetFormat,
    target_distro: TargetDistro,
    /// Optional target release, e.g. `ubuntu:24.04` (empty = host version).
    target_image: String,
    output_dir: PathBuf,
    output_dir_text: String,
    language: Language,
    theme_mode: ThemeMode,
    theme_applied: bool,
    last_theme_check: Instant,
    engine_mode: EngineMode,
    engine: ContainerEngine,
    engine_available: bool,
    distro: DistroInfo,
    /// Host is Ubuntu or derived from it.
    ubuntu_host: bool,
    log: String,
    log_snapshot: String,
    /// Complete run log on the host, written from the first line on.
    current_log_file: Option<PathBuf>,
    log_hovered: bool,
    log_at_bottom: bool,
    log_jump_to_end: bool,
    last_log_selection: Option<egui::text::CCursorRange>,
    last_primary_selection: Option<String>,
    last_url_selection: Option<egui::text::CCursorRange>,
    step: String,
    building: bool,
    build_attempt: u32,
    /// Attempt whose log the user has already saved manually.
    manual_log_saved_attempt: Option<u32>,
    cancel_flag: Arc<AtomicBool>,
    container_id: Arc<Mutex<Option<String>>>,
    receiver: Option<Receiver<BuildEvent>>,
    install_receiver: Option<Receiver<String>>,
    outcome: Option<BuildOutcome>,
    error: Option<String>,
    last_failed_url: Option<String>,
    last_workspace: Option<PathBuf>,
    /// Packages the running attempt has verified and installed, and the target
    /// they belong to. A retry of the same selection reuses them.
    resolved_packages: Vec<String>,
    resolved_target: Option<String>,
    /// Selection (URL, target family and release) the state above belongs to.
    state_selection: Option<String>,
    /// Strategies that already failed for this selection. A retry never repeats
    /// one of them, and the retry offer disappears once the list is complete.
    tried_strategies: HashSet<&'static str>,
    last_log_dir: Option<PathBuf>,
    next_strategy: Option<BuildStrategy>,
    /// Cached count for the settings row; a store load on every frame would
    /// read, merge and rewrite the file.
    learned_rule_count: usize,
    /// The reset confirmation is open.
    show_reset_confirm: bool,
    /// Refuse the build unless Git verifies a signature (opt-in).
    require_signature: bool,
    /// Build from a git archive without `.git` (opt-in).
    isolated_source: bool,
    /// Experimental build options (prototype only). They are filled from the
    /// option popup and reused by a retry; the form itself stays free of
    /// permanent option fields.
    build_defines: String,
    build_features: String,
    no_default_features: bool,
    without_frontend: bool,
    option_rx: Option<Receiver<Result<BuildOptionScan, String>>>,
    /// Cancel signal of the option scan thread (its own flag, so a later build
    /// never re-enables a clone that the user already dismissed).
    option_cancel: Arc<AtomicBool>,
    option_dialog: Option<OptionDialog>,
    preflight_rx: Option<Receiver<Result<crate::core::container::PreflightReport, String>>>,
    /// Offer to delete the clone cache after a successful build.
    cache_prompt: Option<RepoCacheInfo>,
    /// Cache of the failed repository for the error dialog.
    failed_cache: Option<RepoCacheInfo>,
    /// Running automatic cache cleanup; its summary is logged once.
    cleanup_rx: Option<Receiver<crate::core::container::CacheCleanup>>,
    confirm_install: bool,
    hint: Option<String>,
    show_info: bool,
    install_dialog: Option<PathBuf>,
    retry_dialog: bool,
    cross_build_dialog: bool,
    last_build_failed: bool,
    had_build_in_session: bool,
    /// The user cancelled the running build.
    build_cancelled: bool,
    /// A cancel was requested and the old build/container is still winding down.
    cancelling: bool,
    show_cleanup_dialog: bool,
    force_close: bool,
    logo: Option<egui::TextureHandle>,
    app_icon: Option<egui::TextureHandle>,
    linux_badge: Option<egui::TextureHandle>,
    clipboard: Option<arboard::Clipboard>,
}

impl Drop for Git2PkgApp {
    fn drop(&mut self) {
        // A clone that is still running must not outlive the window: it would
        // keep writing the repository cache while the next start reads it.
        crate::core::container::abort_host_commands();
        self.discard_run_log_file();
    }
}

/// A define value is passed on the generated shell command line. Keep it to
/// plain option syntax, never shell metacharacters.
fn safe_option_value(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "._+-/:,".contains(ch))
}

fn safe_option_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|ch: char| ch.is_ascii_digit())
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Features to pass to Cargo. Project defaults stay in place unless the user
/// unchecked one: then `--no-default-features` is required, otherwise the
/// checkbox would have no effect.
fn cargo_feature_selection(options: &[BuildOption]) -> (Vec<String>, bool) {
    let cargo: Vec<&BuildOption> = options
        .iter()
        .filter(|option| {
            option.source == "cargo" && matches!(option.kind, BuildOptionKind::Boolean { .. })
        })
        .collect();
    let defaults: Vec<&str> = cargo
        .iter()
        .filter(|option| matches!(option.kind, BuildOptionKind::Boolean { default: true }))
        .map(|option| option.name.as_str())
        .collect();
    let default_disabled = cargo.iter().any(|option| {
        matches!(option.kind, BuildOptionKind::Boolean { default: true }) && !option.selected
    });
    let selected: Vec<String> = cargo
        .iter()
        .filter(|option| option.selected)
        .map(|option| option.name.clone())
        .collect();
    if default_disabled {
        return (selected, true);
    }
    // Passing a feature that is already part of the default set changes
    // nothing. Only explicit additions are forwarded.
    (
        selected
            .into_iter()
            .filter(|name| !defaults.contains(&name.as_str()))
            .collect(),
        false,
    )
}

/// CMake/Meson options that differ from the project default, in the
/// `KEY=VALUE` form the generated build steps expect.
fn option_defines(options: &[BuildOption]) -> Vec<String> {
    let mut defines = Vec::new();
    for option in options {
        // Cargo features are passed as `--features`, never as a CMake/Meson
        // define. A project can carry both manifests, so the source matters.
        if option.source == "cargo" {
            continue;
        }
        let value = match &option.kind {
            BuildOptionKind::Boolean { default } => {
                if option.selected == *default {
                    continue;
                }
                match option.source.as_str() {
                    "cmake" => {
                        if option.selected {
                            "ON".to_string()
                        } else {
                            "OFF".to_string()
                        }
                    }
                    _ => {
                        if option.selected {
                            "true".to_string()
                        } else {
                            "false".to_string()
                        }
                    }
                }
            }
            BuildOptionKind::Choice { default, .. } => {
                if option.value == *default || option.value.is_empty() {
                    continue;
                }
                option.value.clone()
            }
            BuildOptionKind::Text { default } => {
                if option.value == *default || option.value.is_empty() {
                    continue;
                }
                option.value.clone()
            }
        };
        if !safe_option_name(&option.name) || !safe_option_value(&value) {
            continue;
        }
        defines.push(format!("{}={}", option.name, value));
    }
    defines
}

/// Maximum content height of a dialog: the lower button area stays free.
fn dialog_scroll_height(ctx: &egui::Context) -> f32 {
    (ctx.screen_rect().height() * 0.65).max(160.0)
}

/// Uniform, opaque dialog frame with calm inner padding.
/// Selection a build belongs to: repository URL, target family and release.
/// Packages may only be reused while this key stays identical.
fn selection_key(url: &str, target: TargetDistro, image: &str) -> String {
    format!("{}|{}|{}", url.trim(), target.key(), image.trim())
}

/// Suggested file name for the current build log.
///
/// `git2pkg-build-<repo>-<attempt>.log`: the repository identifies the build,
/// the number keeps the attempts apart.
fn suggested_log_filename(attempt: u32, url: &str) -> String {
    format!(
        "{}-build-{}-{}.log",
        env!("CARGO_PKG_NAME"),
        repository_slug(url),
        attempt.max(1)
    )
}

/// Collision-free log path: existing logs are never overwritten.
fn unique_log_path(dir: &Path, attempt: u32, url: &str) -> PathBuf {
    let base = suggested_log_filename(attempt, url);
    let stem = base.strip_suffix(".log").unwrap_or(&base);
    let mut path = dir.join(&base);
    let mut index = 2;
    while path.exists() {
        path = dir.join(format!("{}-{}.log", stem, index));
        index += 1;
    }
    path
}

fn save_log_to(dir: &Path, attempt: u32, url: &str, log: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let path = unique_log_path(dir, attempt, url);
    fs::write(&path, log.as_bytes())
        .map_err(|error| error.to_string())
        .map(|_| path)
}

/// Keeps the live view bounded so huge builds stay responsive. Only whole
/// lines are dropped from the front; the complete run log keeps everything.
fn trim_live_log_buffer(log: &mut String) {
    const MAX_LIVE_LOG_BYTES: usize = 8 * 1024 * 1024;
    while log.len() > MAX_LIVE_LOG_BYTES {
        match log.find('\n') {
            Some(index) => {
                log.drain(..=index);
            }
            None => {
                log.clear();
                break;
            }
        }
    }
}

fn dialog_frame(ctx: &egui::Context) -> egui::Frame {
    let fill = ctx.style().visuals.window_fill;
    let opaque = egui::Color32::from_rgb(fill.r(), fill.g(), fill.b());
    egui::Frame::window(&ctx.style())
        .fill(opaque)
        .inner_margin(egui::Margin::symmetric(16, 14))
}

/// Effective target family: a selected release (`ubuntu:24.04`) determines it,
/// even if the format dropdown still shows "Automatic".
/// Turns a `sudo` command into one that works from the GUI.
///
/// A GUI process has no terminal, so `sudo` cannot read a password
/// there. `pkexec` opens the graphical polkit dialog; without polkit only
/// the hint remains to run the command in a terminal yourself.
fn install_launcher_with(command: &str, pkexec: bool, terminal: Option<&str>) -> String {
    let trimmed = command.trim_start();
    let Some(rest) = trimmed.strip_prefix("sudo ") else {
        return command.to_string();
    };
    if pkexec {
        return format!("pkexec {rest}");
    }
    if let Some(terminal) = terminal {
        // In the terminal `sudo` is kept - it can ask for the password there.
        let quoted = trimmed.replace('\'', "'\\''");
        return match terminal {
            "gnome-terminal" => format!("gnome-terminal -- sh -c '{quoted}'"),
            "xfce4-terminal" => format!("xfce4-terminal -e \"sh -c '{quoted}'\""),
            _ => format!("{terminal} -e sh -c '{quoted}'"),
        };
    }
    command.to_string()
}

fn command_available(name: &str) -> bool {
    std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {} >/dev/null 2>&1", name))
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Determines the install command actually to be executed.
fn install_launcher(command: &str) -> String {
    let terminal = [
        "x-terminal-emulator",
        "konsole",
        "gnome-terminal",
        "xfce4-terminal",
    ]
    .iter()
    .find(|candidate| command_available(candidate))
    .copied();
    install_launcher_with(command, command_available("pkexec"), terminal)
}

fn effective_target_family(
    target: TargetDistro,
    target_image: &str,
    host: &DistroFamily,
) -> DistroFamily {
    if let Some((distro, _)) = crate::core::distro::parse_target(target_image.trim()) {
        if distro != TargetDistro::Auto {
            return distro.family(host);
        }
    }
    target.family(host)
}

/// Whether the host is Ubuntu or derived from it (`ID` or `ID_LIKE`).
fn is_ubuntu_family(host_id: &str, os_release: &str) -> bool {
    matches!(
        host_id.to_ascii_lowercase().as_str(),
        "ubuntu" | "pop" | "linuxmint" | "lmde"
    ) || os_release
        .lines()
        .filter_map(|line| line.trim().strip_prefix("ID_LIKE="))
        .any(|value| {
            value
                .trim_matches(|c| c == '"' || c == '\'')
                .split_whitespace()
                .any(|like| like.eq_ignore_ascii_case("ubuntu"))
        })
}

/// Target behind the combined "Debian / Ubuntu" dropdown entry. A release
/// that names one of the two wins; otherwise the host decides.
fn debian_entry_target(ubuntu_host: bool, release: &str) -> TargetDistro {
    match crate::core::distro::parse_target(release.trim()) {
        Some((distro @ (TargetDistro::Debian | TargetDistro::Ubuntu), _)) => distro,
        _ if ubuntu_host => TargetDistro::Ubuntu,
        _ => TargetDistro::Debian,
    }
}

fn is_foreign_target(target: TargetDistro, host: &DistroFamily) -> bool {
    target != TargetDistro::Auto && target.family(host) != *host
}

/// Returns the selected part of a log based on char-based cursors.
fn selected_text_from_range(range: Option<egui::text::CCursorRange>, text: &str) -> Option<String> {
    let range = range?;
    if range.primary == range.secondary {
        return None;
    }
    let char_range = range.as_sorted_char_range();
    let chars: Vec<char> = text.chars().collect();
    if char_range.start > chars.len() || char_range.end > chars.len() {
        return None;
    }
    Some(chars[char_range.start..char_range.end].iter().collect())
}

#[cfg(target_os = "linux")]
fn publish_primary_selection(text: &str) {
    if let Ok(mut clipboard) = arboard::Clipboard::new() {
        let _ = clipboard
            .set()
            .clipboard(LinuxClipboardKind::Primary)
            .text(text.to_string());
    }
}

#[cfg(not(target_os = "linux"))]
fn publish_primary_selection(_text: &str) {}

/// Replaces the selected character range (or inserts at the cursor) and returns
/// the new string plus the new cursor position in character indices.
fn replace_text_in_range(
    text: &str,
    range: Option<egui::text::CCursorRange>,
    replacement: &str,
) -> (String, usize) {
    let chars: Vec<char> = text.chars().collect();
    let (start, end) = match range {
        Some(range) => {
            let sorted = range.as_sorted_char_range();
            (sorted.start.min(chars.len()), sorted.end.min(chars.len()))
        }
        None => (chars.len(), chars.len()),
    };
    let mut result: String = chars[..start].iter().collect();
    let cursor = result.chars().count() + replacement.chars().count();
    result.push_str(replacement);
    result.extend(chars[end..].iter());
    (result, cursor)
}

fn store_text_cursor(ctx: &egui::Context, id: egui::Id, range: egui::text::CCursorRange) {
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    state.cursor.set_char_range(Some(range));
    state.store(ctx, id);
}

/// Reads the clipboard text. On Wayland the cached instance can
/// be stale, so always try a fresh instance as a fallback as well.
fn read_clipboard_text(clipboard: &mut Option<arboard::Clipboard>) -> Option<String> {
    if let Some(clipboard) = clipboard.as_mut() {
        if let Ok(text) = clipboard.get_text() {
            return Some(text);
        }
    }
    let mut fresh = arboard::Clipboard::new().ok()?;
    fresh.get_text().ok()
}

/// Read-only buffer for the live log: selectable and copyable, never editable.
struct ReadOnlyText<'a>(&'a str);

impl egui::TextBuffer for ReadOnlyText<'_> {
    fn is_mutable(&self) -> bool {
        false
    }

    fn as_str(&self) -> &str {
        self.0
    }

    fn insert_text(&mut self, _text: &str, _char_index: usize) -> usize {
        0
    }

    fn delete_char_range(&mut self, _char_range: std::ops::Range<usize>) {}

    fn type_id(&self) -> std::any::TypeId {
        std::any::TypeId::of::<ReadOnlyText<'static>>()
    }
}

impl Git2PkgApp {
    pub fn new() -> Self {
        // Create/populate the knowledge file at program start and show a
        // schema migration in the live log.
        let migration_note = MappingStore::load().take_migration_note();
        let language = Language::detect();
        let settings = GuiSettings::load();
        let output_dir = settings
            .output_dir
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| default_output_dir().unwrap_or_default());
        let theme_mode = settings.theme.unwrap_or(ThemeMode::Auto);
        // The target always starts from the detected host. A release or format
        // from an earlier session is never restored: a cross-build target left
        // behind must not decide what this machine builds.
        let target_image = String::new();
        let target_distro = TargetDistro::Auto;
        let distro = detect_distro();
        let os_release = fs::read_to_string("/etc/os-release")
            .or_else(|_| fs::read_to_string("/usr/lib/os-release"))
            .unwrap_or_default();
        let ubuntu_host = is_ubuntu_family(&distro.id, &os_release);
        let mut app = Self {
            url: String::new(),
            target: TargetFormat::NativePackage,
            target_distro,
            target_image,
            output_dir: output_dir.clone(),
            output_dir_text: output_dir.to_string_lossy().into_owned(),
            language,
            theme_mode,
            theme_applied: false,
            last_theme_check: Instant::now(),
            engine_mode: EngineMode::Auto,
            // Only a label until an engine exists: `engine_available` and the
            // disabled start button guard every build.
            engine: detect_engine().unwrap_or(ContainerEngine::Docker),
            engine_available: container_engine_available(),
            distro,
            ubuntu_host,
            log: String::new(),
            log_snapshot: String::new(),
            current_log_file: None,
            log_hovered: false,
            log_at_bottom: true,
            log_jump_to_end: false,
            last_log_selection: None,
            last_primary_selection: None,
            last_url_selection: None,
            step: String::new(),
            building: false,
            build_attempt: 1,
            manual_log_saved_attempt: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            container_id: Arc::new(Mutex::new(None)),
            receiver: None,
            install_receiver: None,
            outcome: None,
            error: None,
            last_failed_url: None,
            last_workspace: None,
            resolved_packages: Vec::new(),
            resolved_target: None,
            state_selection: None,
            tried_strategies: HashSet::new(),
            last_log_dir: settings.last_log_dir.clone(),
            next_strategy: None,
            learned_rule_count: MappingStore::load().learned_rule_count(),
            show_reset_confirm: false,
            require_signature: settings.require_signature.unwrap_or(false),
            isolated_source: settings.isolated_source.unwrap_or(false),
            build_defines: String::new(),
            build_features: String::new(),
            no_default_features: false,
            without_frontend: false,
            option_rx: None,
            option_cancel: Arc::new(AtomicBool::new(false)),
            option_dialog: None,
            preflight_rx: None,
            cache_prompt: None,
            failed_cache: None,
            cleanup_rx: None,
            confirm_install: false,
            hint: None,
            show_info: false,
            install_dialog: None,
            retry_dialog: false,
            cross_build_dialog: false,
            last_build_failed: false,
            had_build_in_session: false,
            build_cancelled: false,
            cancelling: false,
            show_cleanup_dialog: false,
            force_close: false,
            logo: None,
            app_icon: None,
            linux_badge: None,
            clipboard: arboard::Clipboard::new().ok(),
        };
        if let Some(note) = migration_note {
            app.log.push_str(&format!("{note}\n"));
        }
        app.start_cache_cleanup();
        app
    }

    fn texts(&self) -> Texts {
        Texts::new(self.language)
    }

    /// Decodes the embedded PNG once via the `image` crate into an
    /// egui texture. This way the logo works without an external image file.
    fn ensure_logo(&mut self, ctx: &egui::Context) {
        if self.logo.is_some() {
            return;
        }
        let Ok(decoded) = image::load_from_memory(CREATOR_LOGO) else {
            return;
        };
        let rgba = decoded.to_rgba8();
        let (width, height) = rgba.dimensions();
        let pixels = egui::ColorImage::from_rgba_unmultiplied(
            [width as usize, height as usize],
            rgba.as_raw(),
        );
        self.logo = Some(ctx.load_texture("creator_logo", pixels, egui::TextureOptions::LINEAR));
    }

    /// Loads the embedded program icon for the info dialog.
    fn ensure_app_icon(&mut self, ctx: &egui::Context) {
        if self.app_icon.is_some() {
            return;
        }
        let Ok(decoded) = image::load_from_memory(APP_ICON) else {
            return;
        };
        let rgba = decoded.to_rgba8();
        let (width, height) = rgba.dimensions();
        let pixels = egui::ColorImage::from_rgba_unmultiplied(
            [width as usize, height as usize],
            rgba.as_raw(),
        );
        self.app_icon =
            Some(ctx.load_texture("git2pkg_app_icon", pixels, egui::TextureOptions::LINEAR));
    }

    /// Loads the embedded "Made for Linux" badge for the status bar.
    fn ensure_linux_badge(&mut self, ctx: &egui::Context) {
        if self.linux_badge.is_some() {
            return;
        }
        let Ok(decoded) = image::load_from_memory(LINUX_BADGE) else {
            return;
        };
        let rgba = decoded.to_rgba8();
        let (width, height) = rgba.dimensions();
        let pixels = egui::ColorImage::from_rgba_unmultiplied(
            [width as usize, height as usize],
            rgba.as_raw(),
        );
        self.linux_badge =
            Some(ctx.load_texture("made_for_linux_badge", pixels, egui::TextureOptions::LINEAR));
    }

    fn apply_theme(&self, ctx: &egui::Context) {
        if self.theme_mode.is_dark() {
            ctx.set_visuals(egui::Visuals::dark());
        } else {
            ctx.set_visuals(egui::Visuals::light());
        }
    }

    /// Dark green in light mode, bright green in dark mode.
    fn value_color(&self) -> egui::Color32 {
        if self.theme_mode.is_dark() {
            egui::Color32::from_rgb(80, 210, 100)
        } else {
            egui::Color32::from_rgb(0, 140, 0)
        }
    }

    fn language_changed(&mut self) {
        self.error = None;
        self.hint = None;
        if !self.building {
            self.step = self.texts().ready().to_string();
        }
    }

    /// Adopts a typed or preset release image. The family follows the image,
    /// and an unknown image is reported instead of silently using the host.
    fn apply_target_release(&mut self) {
        let value = self.target_image.trim().to_string();
        if value.is_empty() {
            self.target_distro = TargetDistro::Auto;
            self.persist_settings();
            return;
        }
        match crate::core::distro::parse_target(&value) {
            Some((distro, _)) => {
                self.target_distro = distro;
                let family = effective_target_family(distro, &value, &self.distro.family);
                if family != self.distro.family {
                    self.cross_build_dialog = true;
                }
                self.persist_settings();
            }
            None => {
                self.error = Some(self.texts().target_release_invalid(&value));
            }
        }
    }

    fn persist_settings(&self) {
        GuiSettings {
            version: crate::gui::settings::SETTINGS_VERSION,
            output_dir: Some(self.output_dir.clone()),
            theme: Some(self.theme_mode),
            last_log_dir: self.last_log_dir.clone(),
            require_signature: Some(self.require_signature),
            isolated_source: Some(self.isolated_source),
        }
        .save();
    }

    /// Adopts a manually entered path as the actual target.
    fn sync_output_dir(&mut self) {
        let text = self.output_dir_text.trim();
        if !text.is_empty() {
            let selected = PathBuf::from(text);
            if selected != self.output_dir {
                self.output_dir = selected;
                self.persist_settings();
            }
        }
    }

    /// Runs the automatic cache cleanup in a worker thread. Its one log line
    /// appears as soon as the thread is done; an already running cleanup is
    /// not started twice.
    fn start_cache_cleanup(&mut self) {
        if self.cleanup_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(crate::core::container::auto_clean_cache());
        });
        self.cleanup_rx = Some(rx);
    }

    fn start_build(&mut self) {
        self.build_attempt = 1;
        self.manual_log_saved_attempt = None;
        self.last_workspace = None;
        let url = crate::core::container::normalize_repository_url(&self.url);
        self.prepare_build_options(url);
    }

    /// Clone the project once, read its declared options and open the option
    /// popup. The real build starts only after the user confirms.
    fn prepare_build_options(&mut self, url: String) {
        if self.building
            || !self.engine_available
            || self.option_dialog.is_some()
            || self.option_rx.is_some()
        {
            return;
        }
        if url.is_empty() {
            self.error = Some(self.texts().error_empty_url().to_string());
            return;
        }
        if !crate::core::container::is_supported_url(&url) {
            self.error = Some(self.texts().error_bad_scheme().to_string());
            return;
        }
        self.url = url.clone();
        self.persist_settings();
        self.error = None;
        self.hint = None;
        self.option_dialog = Some(OptionDialog {
            url: url.clone(),
            strategy: BuildStrategy::Default,
            options: Vec::new(),
            loading: true,
            error: None,
            extra_defines: String::new(),
            without_frontend: false,
            build_system: BuildSystem::Unknown,
            python_frontend: false,
            show_extra: false,
            auto_start: true,
        });
        let mut config = self.build_config(url, BuildStrategy::Default, false);
        let cancel = Arc::new(AtomicBool::new(false));
        config.cancel_flag = cancel.clone();
        self.option_cancel = cancel;
        let (tx, rx) = mpsc::channel();
        self.option_rx = Some(rx);
        std::thread::spawn(move || {
            let result = detect_build_options(&config, false);
            let _ = tx.send(result);
        });
    }

    /// Reload the repository and its options on explicit request.
    fn refresh_build_options(&mut self) {
        if self.option_rx.is_some() || self.building {
            return;
        }
        let (url, strategy) = {
            let Some(dialog) = self.option_dialog.as_mut() else {
                return;
            };
            dialog.loading = true;
            dialog.error = None;
            dialog.auto_start = false;
            (dialog.url.clone(), dialog.strategy)
        };
        let mut config = self.build_config(url, strategy, false);
        let cancel = Arc::new(AtomicBool::new(false));
        config.cancel_flag = cancel.clone();
        self.option_cancel = cancel;
        let (tx, rx) = mpsc::channel();
        self.option_rx = Some(rx);
        std::thread::spawn(move || {
            let result = detect_build_options(&config, true);
            let _ = tx.send(result);
        });
    }

    /// Feed the confirmed popup selection into the build configuration.
    fn apply_option_dialog(&mut self, dialog: &OptionDialog) {
        let (features, no_default_features) = cargo_feature_selection(&dialog.options);
        let mut defines = option_defines(&dialog.options);
        let extra: Vec<String> = dialog
            .extra_defines
            .split(|ch: char| ch.is_whitespace() || ch == ',')
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect();
        for define in extra {
            let Some((name, value)) = define.split_once('=') else {
                continue;
            };
            if safe_option_name(name) && safe_option_value(value) {
                defines.push(define);
            }
        }
        self.build_features = features.join(" ");
        self.no_default_features = no_default_features;
        self.build_defines = defines.join(" ");
        self.without_frontend = dialog.without_frontend;
    }

    /// Human-readable name of the next strategy in the active language.
    fn next_strategy_label(&self) -> Option<&'static str> {
        self.next_strategy
            .map(|strategy| self.texts().strategy_label(strategy))
    }

    /// New attempt with the existing source code and the next strategy.
    fn start_retry(&mut self) {
        let Some(url) = self.last_failed_url.clone() else {
            return;
        };
        let Some(strategy) = self.next_strategy else {
            return;
        };
        // If the log was already saved manually for this attempt, no
        // second, identical file is created.
        let saved = if self.manual_log_saved_attempt == Some(self.build_attempt) {
            None
        } else {
            self.save_current_log()
        };
        self.build_attempt = self.build_attempt.saturating_add(1);
        self.start_build_with(url, strategy);
        match saved {
            Some(Ok(path)) => {
                self.hint = Some(
                    self.texts()
                        .log_autosaved()
                        .replace("{}", &path.display().to_string()),
                );
            }
            Some(Err(error)) => {
                self.error = Some(self.texts().log_save_failed().replace("{}", &error));
            }
            None => {}
        }
    }

    /// Saves the current log before a retry. The last used
    /// log folder is kept; without a default the output folder is used.
    fn save_current_log(&mut self) -> Option<Result<PathBuf, String>> {
        if self.log.trim().is_empty() {
            return None;
        }
        let dir = self
            .last_log_dir
            .clone()
            .unwrap_or_else(|| self.output_dir.clone());
        let url = self
            .last_failed_url
            .clone()
            .unwrap_or_else(|| self.url.clone());
        let result = save_log_to(&dir, self.build_attempt, &url, &self.full_log_text());
        if result.is_ok() {
            self.last_log_dir = Some(dir);
            self.persist_settings();
        }
        Some(result)
    }

    /// Removes the temporary run log of this process. A file of another
    /// running process is never touched.
    fn discard_run_log_file(&mut self) {
        if let Some(path) = self.current_log_file.take() {
            let _ = fs::remove_file(path);
        }
    }

    /// Complete log for saving: the run file when it exists, otherwise the
    /// live view. The file is never truncated, no matter how long the build ran.
    fn full_log_text(&self) -> String {
        if let Some(path) = &self.current_log_file {
            if let Ok(text) = fs::read_to_string(path) {
                if !text.is_empty() {
                    return text;
                }
            }
        }
        self.log.clone()
    }

    /// Appends a line to the bounded live view only (the core already wrote it
    /// to the complete run log).
    fn append_live_log(&mut self, text: &str) {
        self.log.push_str(text);
        self.log.push('\n');
        self.trim_live_log();
    }

    /// Appends a line to the live view and to the complete run log. Used for
    /// messages produced by the GUI itself (install output, cache notes).
    fn note_log(&mut self, text: &str) {
        self.append_live_log(text);
        if let Some(path) = self.current_log_file.clone() {
            if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(file, "{text}");
            }
        }
    }

    /// Keeps the live view bounded so huge builds stay responsive. Only whole
    /// lines are dropped from the front; the run log keeps everything.
    fn trim_live_log(&mut self) {
        trim_live_log_buffer(&mut self.log);
    }

    /// Drops the remembered packages and the strategy history as soon as the
    /// user changes the repository or the target. Both belong to one selection.
    fn drop_state_if_selection_changed(&mut self) {
        if self.state_selection.is_none() {
            return;
        }
        let current = selection_key(&self.url, self.target_distro, &self.target_image);
        if self.state_selection.as_deref() == Some(current.as_str()) {
            return;
        }
        self.resolved_packages.clear();
        self.resolved_target = None;
        self.tried_strategies.clear();
        self.next_strategy = None;
        self.state_selection = None;
    }

    /// Writes the generic rules to the chosen file.
    fn export_rules_to(&mut self, path: &std::path::Path) {
        let store = MappingStore::load();
        let result = store
            .export_portable_rules()
            .and_then(|text| fs::write(path, text).map_err(|error| error.to_string()));
        match result {
            Ok(()) => {
                self.hint = Some(self.texts().rules_exported(&path.display().to_string()));
            }
            Err(error) => {
                self.error = Some(self.texts().rules_file_error(&error));
            }
        }
    }

    /// Merges a shared rule file into the local store.
    fn import_rules_from(&mut self, path: &std::path::Path) {
        let result = fs::read_to_string(path)
            .map_err(|error| error.to_string())
            .and_then(|text| {
                let mut store = MappingStore::load();
                store.import_portable_rules(&text)
            });
        match result {
            Ok(summary) => {
                self.learned_rule_count = MappingStore::load().learned_rule_count();
                self.hint = Some(self.texts().rules_imported(
                    summary.imported,
                    summary.skipped_existing,
                    summary.rejected,
                ));
            }
            Err(error) => {
                self.error = Some(self.texts().rules_file_error(&error));
            }
        }
    }

    /// Deletes the learned rules with the same logic as the CLI.
    fn reset_learned_rules(&mut self) {
        match MappingStore::reset() {
            Ok(true) => {
                self.learned_rule_count = 0;
                self.hint = Some(self.texts().rules_reset().to_string());
            }
            Ok(false) => {
                self.learned_rule_count = 0;
                self.hint = Some(self.texts().rules_reset_empty().to_string());
            }
            Err(error) => {
                self.error = Some(self.texts().rules_reset_failed(&error));
            }
        }
    }

    /// After a successful build the clone cache is still there. Ask once what
    /// should happen to it, with its size measured in the background.
    fn offer_cache_cleanup(&mut self) {
        let url = crate::core::container::normalize_repository_url(&self.url);
        if url.is_empty() {
            return;
        }
        let Some(path) = repo_cache_path(&url) else {
            return;
        };
        if !path.is_dir() {
            return;
        }
        let size = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&size);
        let measured = path.clone();
        std::thread::spawn(move || {
            let bytes = directory_size(&measured);
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(bytes);
            }
        });
        self.cache_prompt = Some(RepoCacheInfo { url, path, size });
    }

    /// Measures the cache of the repository that just failed, for the delete
    /// button in the error dialog.
    fn measure_failed_cache(&mut self) {
        let url = crate::core::container::normalize_repository_url(
            &self
                .last_failed_url
                .clone()
                .unwrap_or_else(|| self.url.trim().to_string()),
        );
        if url.is_empty() {
            self.failed_cache = None;
            return;
        }
        let Some(path) = repo_cache_path(&url) else {
            self.failed_cache = None;
            return;
        };
        if !path.is_dir() {
            self.failed_cache = None;
            return;
        }
        let size = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&size);
        let measured = path.clone();
        std::thread::spawn(move || {
            let bytes = directory_size(&measured);
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(bytes);
            }
        });
        self.failed_cache = Some(RepoCacheInfo { url, path, size });
    }

    /// Experimental CLI-style options from the form.
    fn build_option_env(&self) -> (String, Vec<String>) {
        let split = |text: &str| -> Vec<String> {
            text.split(|ch: char| ch.is_whitespace() || ch == ',')
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect()
        };
        let defines: Vec<String> = split(&self.build_defines)
            .into_iter()
            .filter(|define| {
                let Some((name, value)) = define.split_once('=') else {
                    return false;
                };
                !name.is_empty()
                    && !name.starts_with(|ch: char| ch.is_ascii_digit())
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                    && !value.is_empty()
                    && value
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || "._+-/:,".contains(ch))
            })
            .collect();
        let features: Vec<String> = split(&self.build_features)
            .into_iter()
            .filter(|feature| {
                !feature.is_empty()
                    && !feature.starts_with(|ch: char| ch.is_ascii_digit() || ch == '-')
                    && feature
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
            })
            .collect();
        let mut env = Vec::new();
        if !defines.is_empty() {
            let flags: Vec<String> = defines.iter().map(|define| format!("-D{define}")).collect();
            env.push(format!("G2P_DEFINES={}", flags.join(" ")));
        }
        if self.without_frontend {
            env.push("G2P_SKIP_FRONTEND=1".to_string());
        }
        let mut cargo_features = String::new();
        if self.no_default_features {
            cargo_features.push_str("--no-default-features");
        }
        if !features.is_empty() {
            if !cargo_features.is_empty() {
                cargo_features.push(' ');
            }
            cargo_features.push_str(&format!("--features {}", features.join(",")));
        }
        (cargo_features, env)
    }

    fn build_config(&self, url: String, strategy: BuildStrategy, carry: bool) -> BuildConfig {
        let (cargo_features, extra_env) = self.build_option_env();
        BuildConfig {
            url,
            git_ref: None,
            target: self.target.clone(),
            target_distro: self.target_distro,
            target_image: crate::core::distro::parse_target(self.target_image.trim())
                .and_then(|(_, image)| image),
            drop_cmake_config: None,
            jobs: None,
            cargo_features,
            distro: self.distro.clone(),
            engine: self.engine.clone(),
            output_dir: self.output_dir.clone(),
            language: self.language,
            strategy,
            repo_script: None,
            cmake_compat: false,
            cstdint_fix: false,
            submodule_fix: false,
            rustup_fix: false,
            newer_gxx: false,
            skip_deps: false,
            include_dirs: Vec::new(),
            extra_env,
            preinstall: if carry {
                self.resolved_packages.clone()
            } else {
                Vec::new()
            },
            preinstall_target: if carry {
                self.resolved_target.clone()
            } else {
                None
            },
            require_signature: self.require_signature,
            isolated_source: self.isolated_source,
            workspace: self.last_workspace.clone(),
            cancel_flag: self.cancel_flag.clone(),
            container_id: self.container_id.clone(),
        }
    }

    fn start_build_with(&mut self, url: String, strategy: BuildStrategy) {
        if self.building || !self.engine_available {
            return;
        }
        let url = crate::core::container::normalize_repository_url(&url);
        let texts = self.texts();
        self.sync_output_dir();
        if let Err(error) = fs::create_dir_all(&self.output_dir) {
            self.error = Some(texts.output_dir_error().replace("{}", &error.to_string()));
            return;
        }
        if url.is_empty() {
            self.error = Some(texts.error_empty_url().to_string());
            return;
        }
        if !crate::core::container::is_supported_url(&url) {
            self.error = Some(texts.error_bad_scheme().to_string());
            return;
        }

        self.url = url.clone();
        self.persist_settings();
        self.last_failed_url = Some(url.clone());
        let has_deps = cached_repo_has_local_dependencies(&url);
        let family =
            effective_target_family(self.target_distro, &self.target_image, &self.distro.family);
        let has_script = cached_repo_has_build_script(&url, &family);
        self.next_strategy =
            next_untried_strategy(strategy, has_deps, has_script, &self.tried_strategies);
        self.building = true;
        self.had_build_in_session = true;
        self.build_cancelled = false;
        self.cancelling = false;
        // Each attempt gets its own signals: a cancelled build must not
        // stop the next one any more or remove its container.
        self.cancel_flag = Arc::new(AtomicBool::new(false));
        self.container_id = Arc::new(Mutex::new(None));
        self.outcome = None;
        self.error = None;
        self.hint = None;
        self.confirm_install = false;
        self.cache_prompt = None;
        self.failed_cache = None;
        self.log.clear();
        // The previous run log is only a temporary file; a new attempt starts
        // a fresh one.
        self.discard_run_log_file();
        self.step = texts.starting().to_string();
        self.note_log(&format!("$ git2pkg build {} ({})", url, self.target.key()));

        let (tx, rx) = mpsc::channel();
        // Only the same selection may reuse the earlier packages: another URL
        // is another project, another target another package source.
        let selection = selection_key(&url, self.target_distro, &self.target_image);
        if self.state_selection.as_deref() != Some(selection.as_str()) {
            self.resolved_packages.clear();
            self.resolved_target = None;
            self.tried_strategies.clear();
            self.next_strategy = None;
        }
        let carry = self.state_selection.as_deref() == Some(selection.as_str());
        self.state_selection = Some(selection);
        self.tried_strategies.insert(strategy.key());
        let config = self.build_config(url, strategy, carry);
        std::thread::spawn(move || run_build(config, tx));
        self.receiver = Some(rx);
    }

    /// Experimental preflight from the form.
    fn start_preflight(&mut self) {
        if self.building || !self.engine_available {
            return;
        }
        let url = crate::core::container::normalize_repository_url(&self.url);
        if url.is_empty() {
            self.error = Some(self.texts().error_empty_url().to_string());
            return;
        }
        if !crate::core::container::is_supported_url(&url) {
            self.error = Some(self.texts().error_bad_scheme().to_string());
            return;
        }
        self.url = url.clone();
        let mut config = self.build_config(url, BuildStrategy::Default, false);
        let (tx, rx) = mpsc::channel();
        self.preflight_rx = Some(rx);
        self.note_log("[preflight] checking the target toolchain...");
        std::thread::spawn(move || {
            let result = run_preflight(&mut config);
            let _ = tx.send(result);
        });
    }

    /// User cancellation: set the flag and release the interface immediately.
    fn cancel_build(&mut self) {
        if !self.building || self.cancelling {
            return;
        }
        self.cancel_flag.store(true, Ordering::Relaxed);
        // A running clone/fetch has no container to stop; kill it right away
        // instead of waiting for the next cancel check.
        crate::core::container::abort_host_commands();
        // Keep `building` true until the worker really stopped. Otherwise a
        // second build can start while the old container/cache is still alive.
        self.cancelling = true;
        // Set immediately: the quit click often comes before the Cancelled event.
        self.build_cancelled = true;
        self.retry_dialog = false;
        self.install_dialog = None;
        self.step = self.texts().cancelling_build().to_string();
        // Live feedback only: the Cancelled event writes the same line to the
        // run log when the worker really stopped.
        self.append_live_log("[warn] build cancelled by the user.");
    }

    /// Quit with cache deletion: stop the build thread and container first,
    /// so the background does not recreate cache files afterwards.
    fn stop_active_build_for_exit(&mut self) {
        if self.building {
            self.cancel_flag.store(true, Ordering::Relaxed);
            crate::core::container::abort_host_commands();
            if let Some(id) = crate::core::container::lock_or_recover(&self.container_id).take() {
                let _ = Command::new(self.engine.binary())
                    .args(["rm", "-f", &id])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            self.building = false;
        }
        if let Some(receiver) = self.receiver.take() {
            // The worker must stop its container and finish cache writes before
            // the process exits; a short wait can leave a lock or partial cache
            // that makes the next start fail.
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                match receiver.try_recv() {
                    Ok(_) => continue,
                    Err(TryRecvError::Disconnected) => break,
                    Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let mut changed = false;
        if let Some(rx) = self.option_rx.take() {
            match rx.try_recv() {
                Ok(Ok(scan)) => {
                    let mut auto_start = false;
                    if let Some(dialog) = self.option_dialog.as_mut() {
                        // A refresh keeps the user's choices for options that
                        // still exist; newly declared options start at their
                        // project default.
                        let previous: HashMap<(String, String), (bool, String)> = dialog
                            .options
                            .iter()
                            .map(|option| {
                                (
                                    (option.source.clone(), option.name.clone()),
                                    (option.selected, option.value.clone()),
                                )
                            })
                            .collect();
                        let mut options = scan.options;
                        for option in &mut options {
                            if let Some((selected, value)) =
                                previous.get(&(option.source.clone(), option.name.clone()))
                            {
                                option.selected = *selected;
                                if !value.is_empty() {
                                    option.value = value.clone();
                                }
                            }
                        }
                        dialog.options = options;
                        dialog.build_system = scan.build_system;
                        dialog.python_frontend = scan.python_frontend;
                        dialog.loading = false;
                        dialog.error = None;
                        auto_start = dialog.auto_start
                            && !option_dialog_needs_ui(
                                &dialog.build_system,
                                dialog.options.is_empty(),
                                dialog.python_frontend,
                            );
                    }
                    if auto_start {
                        if let Some(dialog) = self.option_dialog.take() {
                            self.apply_option_dialog(&dialog);
                            self.option_rx = None;
                            self.start_build_with(dialog.url.clone(), dialog.strategy);
                        }
                    }
                    changed = true;
                }
                Ok(Err(error)) => {
                    if let Some(dialog) = self.option_dialog.as_mut() {
                        dialog.loading = false;
                        dialog.error = Some(error);
                    }
                    changed = true;
                }
                Err(TryRecvError::Empty) => self.option_rx = Some(rx),
                Err(TryRecvError::Disconnected) => {
                    if let Some(dialog) = self.option_dialog.as_mut() {
                        if dialog.loading {
                            dialog.loading = false;
                            dialog.error =
                                Some("option detection stopped unexpectedly".to_string());
                        }
                    }
                    changed = true;
                }
            }
        }
        if let Some(rx) = self.preflight_rx.take() {
            match rx.try_recv() {
                Ok(Ok(report)) => {
                    for line in &report.lines {
                        self.append_live_log(line);
                    }
                    self.hint = Some(if report.ok {
                        "Preflight: all declared requirements are satisfied.".to_string()
                    } else {
                        "Preflight: target cannot satisfy a declared requirement.".to_string()
                    });
                    changed = true;
                }
                Ok(Err(error)) => {
                    self.error = Some(format!("Preflight: {error}"));
                    changed = true;
                }
                Err(TryRecvError::Empty) => self.preflight_rx = Some(rx),
                Err(TryRecvError::Disconnected) => {}
            }
        }
        let mut clear_receiver = false;
        let mut clear_install_receiver = false;
        let mut offer_cache = false;
        let mut start_cache_cleanup = false;
        let mut measure_failed_cache = false;

        if let Some(rx) = &self.receiver {
            loop {
                match rx.try_recv() {
                    Ok(BuildEvent::Step(text)) => {
                        self.step = text;
                        changed = true;
                    }
                    Ok(BuildEvent::ContainerStarted(id)) => {
                        *crate::core::container::lock_or_recover(&self.container_id) = Some(id);
                        changed = true;
                    }
                    Ok(BuildEvent::Workspace(path)) => {
                        self.last_workspace = Some(path);
                        changed = true;
                    }
                    Ok(BuildEvent::LogFile(path)) => {
                        self.current_log_file = Some(path);
                        changed = true;
                    }
                    Ok(BuildEvent::Cancelled) => {
                        self.building = false;
                        self.cancelling = false;
                        self.last_build_failed = true;
                        self.retry_dialog = false;
                        self.install_dialog = None;
                        self.step = self.texts().cancelled_step().to_string();
                        *crate::core::container::lock_or_recover(&self.container_id) = None;
                        clear_receiver = true;
                        changed = true;
                    }
                    Ok(BuildEvent::Log(text)) => {
                        self.log.push_str(&text);
                        self.log.push('\n');
                        trim_live_log_buffer(&mut self.log);
                        changed = true;
                    }
                    Ok(BuildEvent::ResolvedPackages { target, packages }) => {
                        // Keep them for exactly the selection this build was
                        // started with; a later target change drops them.
                        if self.state_selection.is_some() {
                            self.resolved_target = Some(target);
                            self.resolved_packages = packages;
                        }
                    }
                    Ok(BuildEvent::Finished(outcome)) => {
                        self.step = self.texts().success_step().to_string();
                        self.last_build_failed = false;
                        self.build_cancelled = false;
                        self.cancelling = false;
                        self.retry_dialog = false;
                        self.install_dialog = outcome
                            .artifacts
                            .iter()
                            .find(|path| is_system_package(path))
                            .cloned();
                        offer_cache = true;
                        start_cache_cleanup = true;
                        self.outcome = Some(outcome);
                        self.building = false;
                        // The run may have learned something; refresh the counter.
                        self.learned_rule_count = MappingStore::load().learned_rule_count();
                        clear_receiver = true;
                        changed = true;
                    }
                    Ok(BuildEvent::Failed(error)) => {
                        // Always show the retry popup, even after a failed direct fallback.
                        self.retry_dialog = true;
                        start_cache_cleanup = true;
                        measure_failed_cache = true;
                        self.step = self.texts().failed_step().to_string();
                        self.error = Some(error);
                        self.last_build_failed = true;
                        self.install_dialog = None;
                        self.building = false;
                        self.cancelling = false;
                        // A failed run can still learn (negative cache, structure).
                        self.learned_rule_count = MappingStore::load().learned_rule_count();
                        clear_receiver = true;
                        changed = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        if self.building {
                            self.building = false;
                            self.cancelling = false;
                            self.error = Some(self.texts().thread_error().to_string());
                        }
                        clear_receiver = true;
                        changed = true;
                        break;
                    }
                }
            }
        }

        if let Some(rx) = &self.install_receiver {
            loop {
                match rx.try_recv() {
                    Ok(text) => {
                        if let Some(owner) = install_conflict_owner(&text) {
                            let hint = self.texts().install_conflict_hint(
                                &owner,
                                &remove_command(&self.distro.family, &owner),
                            );
                            self.error = Some(hint);
                        } else if text.contains("[install] Exit:") {
                            self.error = Some(self.texts().install_failed().to_string());
                        }
                        self.log.push_str(&text);
                        self.log.push('\n');
                        trim_live_log_buffer(&mut self.log);
                        changed = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        clear_install_receiver = true;
                        changed = true;
                        break;
                    }
                }
            }
        }

        if let Some(rx) = self.cleanup_rx.take() {
            match rx.try_recv() {
                Ok(summary) => {
                    if !summary.is_empty() {
                        self.note_log(&summary.message());
                    }
                    changed = true;
                }
                Err(TryRecvError::Empty) => self.cleanup_rx = Some(rx),
                Err(TryRecvError::Disconnected) => {}
            }
        }
        if offer_cache {
            self.offer_cache_cleanup();
        }
        if start_cache_cleanup {
            self.start_cache_cleanup();
        }
        if measure_failed_cache {
            self.measure_failed_cache();
        }
        if clear_receiver {
            self.receiver = None;
        }
        if clear_install_receiver {
            self.install_receiver = None;
        }
        if changed {
            ctx.request_repaint();
        }
    }

    fn run_confirmed_install(&mut self, command: String) {
        self.note_log(&format!("[install] $ {}", command));
        let via_terminal = runs_in_terminal(&command);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            match Command::new("sh")
                .arg("-c")
                .arg(&command)
                .env("LC_ALL", "C")
                .output()
            {
                Ok(output) => {
                    let mut text = String::new();
                    if via_terminal {
                        text.push_str(
                            "[install] started in the terminal - check its output for the result\n",
                        );
                    }
                    text.push_str(&String::from_utf8_lossy(&output.stdout));
                    text.push_str(&String::from_utf8_lossy(&output.stderr));
                    if !output.status.success() {
                        text.push_str(&format!("[install] Exit: {}\n", output.status));
                    }
                    let _ = tx.send(text);
                }
                Err(error) => {
                    let _ = tx.send(format!("[install] {}", error));
                }
            }
        });
        self.install_receiver = Some(rx);
        self.confirm_install = false;
    }
}

impl Default for Git2PkgApp {
    fn default() -> Self {
        Self::new()
    }
}

impl Git2PkgApp {
    /// Distribution-specific install command behind `pkexec`.
    /// Commands that install a built package, in order: the package index is
    /// refreshed first so stale mirror metadata cannot break the install.
    fn install_args(&self, path: &Path) -> Vec<Vec<String>> {
        install_commands(&self.distro.family, path)
    }

    /// Runs the installation and writes the result to the live log.
    fn run_install(&mut self, path: &Path) {
        let texts = self.texts();
        let running = texts.install_running().to_string();
        let ok = texts.install_ok().to_string();
        let failed = texts.install_failed().to_string();
        let mirror_hint = texts.install_mirror_error().to_string();
        let commands = self.install_args(path);
        self.note_log(&format!("[install] {}", running));
        // One `pkexec` call for the whole sequence: refresh and install share
        // a single authentication dialog instead of asking for the password
        // once per command. The first command may fail without blocking the
        // install, so `;` joins them.
        let script = commands
            .iter()
            .map(|command| shell_join_command(command))
            .collect::<Vec<_>>()
            .join(" ; ");
        let full = ["pkexec", "env", "LC_ALL=C", "sh", "-c", script.as_str()];
        self.note_log(&format!("[install] $ {}", full.join(" ")));
        let output = match Command::new(full[0]).args(&full[1..]).output() {
            Ok(output) => output,
            Err(error) => {
                self.note_log(&format!(
                    "[install] {} {} {}",
                    failed,
                    error,
                    path.display()
                ));
                self.install_dialog = None;
                return;
            }
        };
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        for line in stdout.lines() {
            self.note_log(&format!("[out] {}", line));
        }
        for line in stderr.lines() {
            self.note_log(&format!("[err] {}", line));
        }
        if !output.status.success() {
            self.note_log(&format!(
                "[install] {} {} {}",
                failed,
                output.status,
                path.display()
            ));
            let detail = format!("{stdout}\n{stderr}");
            if let Some(owner) = install_conflict_owner(&detail) {
                let hint = texts
                    .install_conflict_hint(&owner, &remove_command(&self.distro.family, &owner));
                self.note_log(&format!("[install] {hint}"));
                self.error = Some(hint);
            } else if looks_like_mirror_error(&detail) {
                self.note_log(&format!("[install] {}", mirror_hint));
                self.error = Some(mirror_hint.clone());
            } else {
                self.error = Some(format!("{} {}", failed, output.status));
            }
            self.install_dialog = None;
            return;
        }
        self.note_log(&format!("[install] {}", ok));
        self.install_dialog = None;
    }
}

/// Quotes one argument for a POSIX shell command line.
fn shell_quote_arg(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Joins an argument vector into one shell-quoted command.
fn shell_join_command(args: &[String]) -> String {
    args.iter()
        .map(|arg| shell_quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Commands that install a built package, in order. The package index is
/// refreshed first: a stale mirror cache otherwise turns the dependency
/// downloads of the install into 404 responses.
fn install_commands(family: &DistroFamily, path: &Path) -> Vec<Vec<String>> {
    let package = path.to_string_lossy().into_owned();
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.ends_with(".pkg.tar.zst") {
        // Never `pacman -Sy` here: syncing the database without upgrading
        // installed packages is a partial upgrade and can break the host.
        return vec![vec![
            "pacman".to_string(),
            "-U".to_string(),
            "--noconfirm".to_string(),
            package,
        ]];
    }
    if name.ends_with(".deb") {
        return vec![
            vec!["apt-get".to_string(), "update".to_string()],
            vec![
                "apt-get".to_string(),
                "install".to_string(),
                "-y".to_string(),
                package,
            ],
        ];
    }
    if *family == DistroFamily::Suse {
        return vec![
            vec![
                "zypper".to_string(),
                "--non-interactive".to_string(),
                "refresh".to_string(),
            ],
            vec![
                "zypper".to_string(),
                "--non-interactive".to_string(),
                "install".to_string(),
                "--allow-unsigned-rpm".to_string(),
                package,
            ],
        ];
    }
    vec![vec![
        "dnf".to_string(),
        "install".to_string(),
        "-y".to_string(),
        "--refresh".to_string(),
        package,
    ]]
}

/// Names the package that owns a conflicting file. Pacman, dpkg/apt and
/// zypper/rpm each use a different sentence, but all name the owner.
fn install_conflict_owner(output: &str) -> Option<String> {
    let lower = output.to_ascii_lowercase();
    let conflict = lower.contains("conflicting files")
        || lower.contains("exists in filesystem")
        || lower.contains("which is also in package")
        || lower.contains("conflicts with file from package")
        || lower.contains("file conflict");
    if !conflict {
        return None;
    }
    let mut lines = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .peekable();
    while let Some(line) = lines.next() {
        if let Some((_, rest)) = line.split_once("(owned by ") {
            let owner = rest.trim_end_matches(')').trim();
            if !owner.is_empty() {
                return Some(owner.to_string());
            }
        }
        if let Some((_, rest)) = line.split_once("which is also in package ") {
            let owner = rest.split_whitespace().next().unwrap_or("").trim();
            if !owner.is_empty() {
                return Some(owner.to_string());
            }
        }
        if let Some((_, rest)) = line.split_once("conflicts with file from package") {
            let owner = rest.split_whitespace().next().unwrap_or("").trim();
            if !owner.is_empty() {
                return Some(owner.to_string());
            }
            // zypper puts the owning package on the following line.
            if let Some(next) = lines.peek() {
                let owner = next.split_whitespace().next().unwrap_or("").trim();
                if !owner.is_empty() {
                    return Some(owner.to_string());
                }
            }
        }
    }
    None
}

/// Command that removes the conflicting package on the host.
fn remove_command(family: &DistroFamily, owner: &str) -> String {
    let manager = match family {
        DistroFamily::Arch | DistroFamily::Unknown => "pacman -Rns",
        DistroFamily::Debian => "apt remove",
        DistroFamily::Fedora => "dnf remove",
        DistroFamily::Suse => "zypper remove",
    };
    format!("sudo {manager} {owner}")
}

/// A terminal launcher returns as soon as it has started; the GUI cannot see
/// the install result in that case.
fn runs_in_terminal(command: &str) -> bool {
    let first = command.split_whitespace().next().unwrap_or("");
    [
        "x-terminal-emulator",
        "konsole",
        "gnome-terminal",
        "xfce4-terminal",
    ]
    .contains(&first)
}

/// A failed install whose output names a download or mirror problem.
fn looks_like_mirror_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    [
        "404",
        "failed to retrieve",
        "failed to download",
        "could not resolve",
        "cannot download",
        "mirror",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// One form row with a fixed label column and a control column. Whatever the
/// content places last ends exactly on the form's right edge, so every control
/// shares one right line.
fn form_row(
    ui: &mut egui::Ui,
    label_width: f32,
    control_width: f32,
    label: &str,
    content: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(label_width, ui.available_height()),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                // A child ui advances the cursor by its content, not by the
                // requested size; without this the columns shift per row.
                ui.set_min_width(label_width);
                ui.label(label);
            },
        );
        ui.allocate_ui_with_layout(
            egui::vec2(control_width, ui.available_height()),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(control_width);
                content(ui);
            },
        );
    });
}

/// Only real system packages trigger the install dialog.
fn is_system_package(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    name.ends_with(".pkg.tar.zst") || name.ends_with(".deb") || name.ends_with(".rpm")
}

impl eframe::App for Git2PkgApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.building || self.option_rx.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        if ctx.input(|i| i.viewport().close_requested())
            && !self.force_close
            && self.had_build_in_session
            && (self.last_build_failed || self.building || self.build_cancelled)
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.show_cleanup_dialog = true;
        }
        if !self.theme_applied
            || (self.theme_mode == ThemeMode::Auto
                && self.last_theme_check.elapsed() >= Duration::from_secs(3))
        {
            self.apply_theme(ctx);
            self.theme_applied = true;
            self.last_theme_check = Instant::now();
        }

        self.ensure_logo(ctx);
        self.ensure_app_icon(ctx);
        self.ensure_linux_badge(ctx);
        self.poll(ctx);
        self.drop_state_if_selection_changed();
        let texts = self.texts();

        // Toolbar: top right theme, language and container engine.
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.strong("git2pkg");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Keep the rightmost control off the window edge.
                    ui.add_space(8.0);
                    if ui
                        .add(
                            egui::Button::new(texts.info_button())
                                .corner_radius(egui::CornerRadius::same(8))
                                .min_size(egui::vec2(46.0, 20.0))
                                .selected(self.show_info),
                        )
                        .on_hover_text(texts.info_button())
                        .clicked()
                    {
                        self.show_info = !self.show_info;
                    }

                    ui.add_enabled_ui(!self.building, |ui| {
                        egui::ComboBox::from_id_salt("rules-menu")
                            .selected_text(texts.rules_menu())
                            .show_ui(ui, |ui| {
                                ui.label(format!(
                                    "{} {}",
                                    texts.learned_rules(),
                                    self.learned_rule_count
                                ));
                                ui.separator();
                                if ui.button(texts.export_rules()).clicked() {
                                    if let Some(path) = rfd::FileDialog::new()
                                        .set_file_name("git2pkg-rules-export.json")
                                        .add_filter("JSON", &["json"])
                                        .save_file()
                                    {
                                        self.export_rules_to(&path);
                                    }
                                }
                                if ui.button(texts.import_rules()).clicked() {
                                    if let Some(path) = rfd::FileDialog::new()
                                        .add_filter("JSON", &["json"])
                                        .pick_file()
                                    {
                                        self.import_rules_from(&path);
                                    }
                                }
                                ui.separator();
                                if ui.button(texts.reset_rules()).clicked() {
                                    self.show_reset_confirm = true;
                                }
                            });
                    });

                    let theme_text = format!(
                        "{} {}",
                        texts.status_theme(),
                        texts.theme_label(self.theme_mode)
                    );
                    if ui.button(theme_text).clicked() {
                        self.theme_mode = self.theme_mode.next();
                        self.apply_theme(ctx);
                        self.persist_settings();
                    }

                    let lang_text =
                        format!("{} {}", texts.status_language(), self.language.label());
                    egui::ComboBox::from_id_salt("language")
                        .selected_text(lang_text)
                        .show_ui(ui, |ui| {
                            for option in Language::ALL {
                                if ui
                                    .selectable_value(&mut self.language, option, option.label())
                                    .clicked()
                                {
                                    self.language_changed();
                                }
                            }
                        });

                    let engine_text =
                        format!("{} {}", texts.status_engine(), self.engine_mode.label());
                    egui::ComboBox::from_id_salt("engine")
                        .selected_text(engine_text)
                        .show_ui(ui, |ui| {
                            for option in EngineMode::ALL {
                                if ui
                                    .selectable_value(&mut self.engine_mode, option, option.label())
                                    .clicked()
                                {
                                    self.engine = self
                                        .engine_mode
                                        .resolve()
                                        .unwrap_or(ContainerEngine::Docker);
                                    self.engine_available =
                                        container_engine_installed(&self.engine);
                                }
                            }
                        });
                });
            });
        });

        // Status bar: one line with all system info, exactly centered bar below it.
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            let green = self.value_color();
            ui.horizontal(|ui| {
                ui.strong(texts.status_host());
                ui.colored_label(green, self.distro.name.as_str());
                ui.separator();
                ui.strong(texts.status_id());
                ui.colored_label(green, self.distro.id.as_str());
                ui.separator();
                ui.strong(texts.status_image());
                ui.colored_label(green, self.distro.base_image.as_str());
                let target_image = crate::core::distro::effective_image(
                    &self.distro,
                    self.target_distro,
                    &self.target_image,
                );
                if target_image != self.distro.base_image {
                    ui.separator();
                    ui.strong(texts.status_target());
                    ui.colored_label(green, target_image);
                }
                ui.separator();
                ui.strong(texts.status_search());
                ui.colored_label(green, self.distro.search_command.as_str());
                ui.separator();
                ui.strong(texts.status_engine());
                ui.colored_label(green, self.engine.label());
                ui.separator();
                ui.strong(texts.status_step());
                ui.colored_label(green, self.step.as_str());
            });
        });

        // Log actions and status are docked at the bottom and remain
        // always visible and operable even after a failed build.
        egui::TopBottomPanel::bottom("log_actions").show(ctx, |ui| {
            ui.separator();
            if let Some(error) = &self.error {
                ui.add(
                    egui::Label::new(egui::RichText::new(error).color(egui::Color32::RED))
                        .truncate(),
                );
            }
            if let Some(hint) = &self.hint {
                ui.add(
                    egui::Label::new(egui::RichText::new(hint).color(egui::Color32::GREEN))
                        .truncate(),
                );
            }
        });

        // About / info dialog, centered and in all five languages.
        let mut about_open = self.show_info;
        let mut close_clicked = false;
        egui::Window::new(texts.info_title())
            .open(&mut about_open)
            .default_pos(ctx.available_rect().center() - egui::vec2(220.0, 140.0))
            .resizable(false)
            .collapsible(false)
            .movable(true)
            .constrain(true)
            .frame(dialog_frame(ctx))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(dialog_scroll_height(ctx))
                    .show(ui, |ui| {
                        if let Some(texture) = &self.app_icon {
                            ui.vertical_centered(|ui| {
                                ui.add(
                                    egui::Image::from_texture(texture)
                                        .max_size(egui::vec2(64.0, 64.0))
                                        .maintain_aspect_ratio(true),
                                );
                            });
                            ui.add_space(6.0);
                        }
                        if let Some(texture) = &self.logo {
                            ui.vertical_centered(|ui| {
                                ui.add(
                                    egui::Image::from_texture(texture)
                                        .max_size(egui::vec2(190.0, 60.0))
                                        .maintain_aspect_ratio(true),
                                );
                            });
                            ui.add_space(6.0);
                        }
                        ui.heading(format!("git2pkg v{}", env!("CARGO_PKG_VERSION")));
                        ui.add_space(4.0);
                        ui.label(texts.about_description());
                        ui.add_space(6.0);
                        ui.label("License: GNU GPLv3");
                        ui.label(format!(
                            "{} {}",
                            texts.learned_rules(),
                            self.learned_rule_count
                        ));
                        ui.add_space(6.0);
                        if ui.link(texts.link_repository()).clicked() {
                            let _ = open::that(env!("CARGO_PKG_REPOSITORY"));
                        }
                    });
                ui.separator();
                if ui.button(texts.close()).clicked() {
                    close_clicked = true;
                }
            });
        if close_clicked {
            about_open = false;
        }
        self.show_info = about_open;

        // Reset confirmation: deleting the learned rules must never be a
        // single accidental click.
        if self.show_reset_confirm {
            let title = self.texts().reset_title().to_string();
            let body = self.texts().reset_body().to_string();
            let cancel = self.texts().cancel().to_string();
            let confirm = self.texts().reset_confirm().to_string();
            let mut reset = false;
            let mut close = false;
            egui::Window::new(&title)
                .default_pos(ctx.available_rect().center() - egui::vec2(210.0, 120.0))
                .resizable(false)
                .collapsible(false)
                .movable(true)
                .constrain(true)
                .frame(dialog_frame(ctx))
                .show(ctx, |ui| {
                    ui.set_max_width(420.0);
                    ui.label(&body);
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!self.building, egui::Button::new(&confirm))
                            .clicked()
                        {
                            reset = true;
                        }
                        if ui.button(&cancel).clicked() {
                            close = true;
                        }
                    });
                });
            if reset || close {
                self.show_reset_confirm = false;
            }
            if reset {
                self.reset_learned_rules();
            }
        }

        // Build option popup: shown once the project manifests have been read.
        // The build itself starts only after the user confirms.
        if let Some(mut dialog) = self.option_dialog.take() {
            let mut start = false;
            let mut cancel = false;
            let mut refresh = false;
            egui::Window::new(texts.build_options_title())
                .default_pos(ctx.available_rect().center() - egui::vec2(330.0, 260.0))
                .resizable(true)
                .collapsible(false)
                .movable(true)
                .constrain(true)
                .frame(dialog_frame(ctx))
                .show(ctx, |ui| {
                    // Enter confirms the popup like the Start button; consume the
                    // key first so a focused text field does not swallow it.
                    let enter_pressed = !dialog.loading
                        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                    ui.set_max_width(660.0);
                    ui.horizontal(|ui| {
                        ui.label(texts.build_options_project());
                        if !dialog.loading && ui.link(texts.build_options_refresh()).clicked() {
                            refresh = true;
                        }
                    });
                    ui.monospace(dialog.url.as_str());
                    ui.add_space(4.0);
                    if dialog.loading {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(texts.build_options_loading());
                        });
                    } else {
                        if let Some(error) = &dialog.error {
                            ui.colored_label(
                                egui::Color32::from_rgb(220, 60, 60),
                                texts.build_options_detection_failed().replace("{}", error),
                            );
                            ui.label(texts.build_options_detection_fallback());
                        }
                        if dialog.options.is_empty() {
                            ui.label(texts.build_options_none());
                        } else {
                            egui::ScrollArea::vertical()
                                .max_height(340.0)
                                .show(ui, |ui| {
                                    for (source, label) in [
                                        ("cargo", texts.build_options_cargo_group()),
                                        ("cmake", texts.build_options_cmake_group()),
                                        ("meson", texts.build_options_meson_group()),
                                    ] {
                                        let indices: Vec<usize> = dialog
                                            .options
                                            .iter()
                                            .enumerate()
                                            .filter(|(_, option)| option.source == source)
                                            .map(|(index, _)| index)
                                            .collect();
                                        if indices.is_empty() {
                                            continue;
                                        }
                                        ui.add_space(6.0);
                                        ui.strong(label);
                                        for index in indices {
                                            let option = &mut dialog.options[index];
                                            let name = option.name.clone();
                                            match &mut option.kind {
                                                BuildOptionKind::Boolean { .. } => {
                                                    ui.checkbox(&mut option.selected, &name);
                                                }
                                                BuildOptionKind::Text { .. } => {
                                                    ui.horizontal(|ui| {
                                                        ui.label(&name);
                                                        ui.add(
                                                            egui::TextEdit::singleline(
                                                                &mut option.value,
                                                            )
                                                            .desired_width(280.0),
                                                        );
                                                    });
                                                }
                                                BuildOptionKind::Choice { choices, .. } => {
                                                    ui.horizontal(|ui| {
                                                        ui.label(&name);
                                                        egui::ComboBox::from_id_salt((
                                                            option.source.clone(),
                                                            name.clone(),
                                                        ))
                                                        .selected_text(option.value.clone())
                                                        .show_ui(ui, |ui| {
                                                            for choice in choices.iter() {
                                                                ui.selectable_value(
                                                                    &mut option.value,
                                                                    choice.clone(),
                                                                    choice,
                                                                );
                                                            }
                                                        });
                                                    });
                                                }
                                            }
                                            if !option.description.is_empty() {
                                                ui.label(
                                                    egui::RichText::new(&option.description)
                                                        .small()
                                                        .weak(),
                                                );
                                            }
                                        }
                                    }
                                });
                        }
                        if dialog.python_frontend {
                            ui.separator();
                            ui.checkbox(
                                &mut dialog.without_frontend,
                                texts.build_options_skip_frontend(),
                            );
                        }
                        // The manual field is a fallback for options that are
                        // not declared in the manifests. Hide it unless the
                        // project can actually consume CMake/Meson defines.
                        let can_take_manual =
                            dialog.options.iter().any(|option| option.source != "cargo")
                                || matches!(
                                    dialog.build_system,
                                    BuildSystem::CMake | BuildSystem::Meson | BuildSystem::Unknown
                                );
                        if can_take_manual {
                            ui.separator();
                            if dialog.show_extra {
                                ui.label(texts.build_options_extra());
                                ui.add(
                                    egui::TextEdit::singleline(&mut dialog.extra_defines)
                                        .hint_text("KEY=VALUE KEY=VALUE")
                                        .desired_width(420.0),
                                );
                                ui.label(
                                    egui::RichText::new(texts.build_options_note())
                                        .small()
                                        .weak(),
                                );
                            } else if ui.link(texts.build_options_advanced()).clicked() {
                                dialog.show_extra = true;
                            }
                        }
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        if enter_pressed
                            || ui
                                .add_enabled(
                                    !dialog.loading,
                                    egui::Button::new(texts.build_start()),
                                )
                                .clicked()
                        {
                            start = true;
                        }
                        if ui.button(texts.cancel()).clicked() {
                            cancel = true;
                        }
                    });
                });
            if start {
                self.apply_option_dialog(&dialog);
                self.option_rx = None;
                self.start_build_with(dialog.url.clone(), dialog.strategy);
            } else if cancel {
                // The clone behind the popup must stop too; otherwise it keeps
                // writing the repository cache while the next build reads it.
                self.option_cancel.store(true, Ordering::Relaxed);
                crate::core::container::abort_host_commands();
                self.option_rx = None;
                self.hint = Some(texts.build_cancelled_hint().to_string());
            } else {
                self.option_dialog = Some(dialog);
                if refresh {
                    self.refresh_build_options();
                }
            }
        }

        // Automatic install dialog after a successful package build.
        if let Some(package) = self.install_dialog.clone() {
            let title = self.texts().install_success_title().to_string();
            let body = self.texts().install_success_body().to_string();
            let question = self.texts().install_question().to_string();
            let now = self.texts().install_now().to_string();
            let later = self.texts().install_later().to_string();
            let target_family = effective_target_family(
                self.target_distro,
                &self.target_image,
                &self.distro.family,
            );
            let is_native = target_family == self.distro.family;
            let target_name = match target_family {
                DistroFamily::Arch => "Arch Linux / CachyOS",
                DistroFamily::Debian => "Debian / Ubuntu / Linux Mint",
                DistroFamily::Fedora => "Fedora / RHEL",
                DistroFamily::Suse => "openSUSE",
                DistroFamily::Unknown => "Linux",
            };
            let cross_hint = self.texts().cross_build_hint(target_name);
            let open_folder = self.texts().open_output_folder().to_string();
            let close_only = self.texts().close_only().to_string();
            let mut close_clicked = false;
            let mut install_clicked = false;
            let mut open_clicked = false;
            egui::Window::new(&title)
                .default_pos(ctx.available_rect().center() - egui::vec2(220.0, 140.0))
                .resizable(false)
                .collapsible(false)
                .movable(true)
                .constrain(true)
                .frame(dialog_frame(ctx))
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(dialog_scroll_height(ctx))
                        .show(ui, |ui| {
                            ui.label(&body);
                            ui.monospace(package.to_string_lossy());
                            ui.add_space(6.0);
                            if is_native {
                                ui.label(&question);
                            } else {
                                ui.label(&cross_hint);
                            }
                        });
                    ui.separator();
                    ui.horizontal(|ui| {
                        if is_native {
                            if ui.button(&now).clicked() {
                                install_clicked = true;
                            }
                            if ui.button(&later).clicked() {
                                close_clicked = true;
                            }
                        } else {
                            if ui.button(&open_folder).clicked() {
                                open_clicked = true;
                            }
                            if ui.button(&close_only).clicked() {
                                close_clicked = true;
                            }
                        }
                    });
                });
            if install_clicked {
                self.run_install(&package);
            } else if open_clicked {
                if let Err(error) = Command::new("xdg-open").arg(&self.output_dir).spawn() {
                    self.error = Some(
                        self.texts()
                            .open_folder_error()
                            .replace("{}", &error.to_string()),
                    );
                }
            } else if close_clicked {
                self.install_dialog = None;
            }
        }

        // After a successful build (once the install dialog is gone) the clone
        // cache can be kept for the next run or deleted right away.
        let cache_offer = self.cache_prompt.as_ref().map(|prompt| {
            (
                prompt.url.clone(),
                prompt.path.clone(),
                *crate::core::container::lock_or_recover(&prompt.size),
            )
        });
        if let Some((url, path, measured)) = cache_offer {
            if self.install_dialog.is_none() {
                match measured {
                    Some(bytes) => {
                        let size_text = human_size(bytes);
                        let title = self.texts().cache_title().to_string();
                        let body = self
                            .texts()
                            .cache_body(&path.display().to_string(), &size_text);
                        let keep = self.texts().cache_keep().to_string();
                        let delete = self.texts().cache_delete().to_string();
                        let mut keep_clicked = false;
                        let mut delete_clicked = false;
                        egui::Window::new(&title)
                            .default_pos(ctx.available_rect().center() - egui::vec2(220.0, 110.0))
                            .resizable(false)
                            .collapsible(false)
                            .movable(true)
                            .constrain(true)
                            .frame(dialog_frame(ctx))
                            .show(ctx, |ui| {
                                ui.set_max_width(460.0);
                                ui.label(&body);
                                ui.separator();
                                ui.horizontal(|ui| {
                                    if ui.button(&keep).clicked() {
                                        keep_clicked = true;
                                    }
                                    if ui.button(&delete).clicked() {
                                        delete_clicked = true;
                                    }
                                });
                            });
                        if keep_clicked {
                            self.cache_prompt = None;
                            self.hint = Some(self.texts().cache_kept().to_string());
                        } else if delete_clicked {
                            self.cache_prompt = None;
                            match remove_repo_cache(&url) {
                                Ok(true) => {
                                    self.note_log("[cache] repository cache removed");
                                    self.hint = Some(self.texts().cache_removed(&size_text));
                                }
                                Ok(false) => {
                                    self.hint = Some(self.texts().cache_removed(&size_text));
                                }
                                Err(error) => {
                                    self.error = Some(self.texts().cache_remove_failed(&error));
                                }
                            }
                        }
                    }
                    None => ctx.request_repaint_after(Duration::from_millis(200)),
                }
            }
        }

        // Hint when a cross-build target is actively selected, centered and legible.
        if self.cross_build_dialog {
            let title = self.texts().target_format().to_string();
            let body = self.texts().cross_build_warning().to_string();
            let ok = self.texts().ok_understood().to_string();
            let mut open = true;
            let mut close = false;
            egui::Window::new(&title)
                .open(&mut open)
                .default_pos(ctx.available_rect().center() - egui::vec2(220.0, 140.0))
                .resizable(false)
                .collapsible(false)
                .movable(true)
                .constrain(true)
                .frame(dialog_frame(ctx))
                .show(ctx, |ui| {
                    ui.set_max_width(440.0);
                    egui::ScrollArea::vertical()
                        .max_height(dialog_scroll_height(ctx))
                        .show(ui, |ui| {
                            ui.label(&body);
                        });
                    ui.separator();
                    if ui.button(&ok).clicked() {
                        close = true;
                    }
                });
            if !open || close {
                self.cross_build_dialog = false;
            }
        }

        // Automatic retry popup when the auto-resolver found nothing more.
        if self.retry_dialog {
            let title = self.texts().retry_failed_title().to_string();
            let question = self.texts().retry_failed_question().to_string();
            let yes = self.texts().retry_failed_yes().to_string();
            let no = self.texts().retry_failed_cancel().to_string();
            // Without an untried strategy there is nothing to retry: the offer
            // and its question disappear, only the reason and the exit remain.
            let next = self
                .next_strategy_label()
                .map(|label| self.texts().next_strategy(label));
            let exhausted = self.texts().retry_exhausted().to_string();
            // The failed repository's clone can be removed right here.
            let failed_cache = self.failed_cache.as_ref().map(|info| {
                let size = *crate::core::container::lock_or_recover(&info.size);
                (info.url.clone(), info.path.clone(), size)
            });
            let delete_cache = failed_cache.as_ref().and_then(|(_, _, size)| {
                size.map(|bytes| self.texts().cache_delete_size(&human_size(bytes)))
            });
            if delete_cache.is_none() && failed_cache.is_some() {
                // The size is still being measured.
                ctx.request_repaint_after(Duration::from_millis(200));
            }
            let mut retry = false;
            let mut cancel = false;
            let mut delete_clicked = false;
            egui::Window::new(&title)
                .default_pos(ctx.available_rect().center() - egui::vec2(220.0, 140.0))
                .resizable(false)
                .collapsible(false)
                .movable(true)
                .constrain(true)
                .frame(dialog_frame(ctx))
                .show(ctx, |ui| {
                    ui.set_max_width(440.0);
                    egui::ScrollArea::vertical()
                        .max_height(dialog_scroll_height(ctx))
                        .show(ui, |ui| match &next {
                            Some(next) => {
                                ui.strong(next);
                                ui.add_space(6.0);
                                ui.label(&question);
                            }
                            None => {
                                ui.strong(&exhausted);
                            }
                        });
                    ui.separator();
                    ui.horizontal(|ui| {
                        if next.is_some() && ui.button(&yes).clicked() {
                            retry = true;
                        }
                        if ui.button(&no).clicked() {
                            cancel = true;
                        }
                        if let Some(label) = &delete_cache {
                            if ui.button(label).clicked() {
                                delete_clicked = true;
                            }
                        }
                    });
                });
            if delete_clicked {
                if let Some((url, _, size)) = failed_cache {
                    match remove_repo_cache(&url) {
                        Ok(removed) => {
                            if removed {
                                self.note_log("[cache] repository cache removed");
                            }
                            self.hint = Some(
                                self.texts()
                                    .cache_removed(&human_size(size.unwrap_or_default())),
                            );
                            self.failed_cache = None;
                            self.retry_dialog = false;
                        }
                        Err(error) => {
                            self.error = Some(self.texts().cache_remove_failed(&error));
                        }
                    }
                }
            } else if retry || cancel {
                self.retry_dialog = false;
                if retry {
                    self.start_retry();
                }
            }
        }

        // Cleanup prompt on exit after a failed build.
        if self.show_cleanup_dialog {
            let title = self.texts().cleanup_title().to_string();
            let body = self.texts().cleanup_body().to_string();
            let all = self.texts().cleanup_delete_all().to_string();
            let artifacts = self.texts().cleanup_delete_artifacts().to_string();
            let nothing = self.texts().cleanup_delete_nothing().to_string();
            // 1 = everything, 2 = only build leftovers, 3 = nothing.
            let mut choice: u8 = 0;
            egui::Window::new(&title)
                .default_pos(ctx.available_rect().center() - egui::vec2(220.0, 140.0))
                .resizable(false)
                .collapsible(false)
                .movable(true)
                .constrain(true)
                .frame(dialog_frame(ctx))
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(dialog_scroll_height(ctx))
                        .show(ui, |ui| {
                            ui.label(&body);
                        });
                    ui.separator();
                    if ui.button(&all).clicked() {
                        choice = 1;
                    }
                    if ui.button(&artifacts).clicked() {
                        choice = 2;
                    }
                    if ui.button(&nothing).clicked() {
                        choice = 3;
                    }
                });
            match choice {
                1 | 2 => {
                    // The cleanup question is the single confirmation; remove
                    // the chosen cache and close.
                    self.stop_active_build_for_exit();
                    if choice == 1 {
                        cleanup_all_cache_with(self.engine.clone(), &self.distro.base_image);
                    } else {
                        cleanup_all_builds_with(self.engine.clone(), &self.distro.base_image);
                    }
                    self.last_build_failed = false;
                    self.show_cleanup_dialog = false;
                    self.force_close = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                3 => {
                    // "Keep everything" must still stop a running build: an
                    // orphaned container would keep compiling after the window
                    // is gone and the next start would collide with it.
                    self.stop_active_build_for_exit();
                    self.show_cleanup_dialog = false;
                    self.force_close = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                _ => {}
            }
        }

        // Result actions in their own lower panel: never hidden by the
        // log window or cut off at the window edge.
        if self.outcome.is_some() {
            let artifacts: Vec<String> = self
                .outcome
                .as_ref()
                .map(|outcome| {
                    outcome
                        .artifacts
                        .iter()
                        .map(|path| path.to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            let recipe = self
                .outcome
                .as_ref()
                .map(|outcome| outcome.recipe.clone())
                .unwrap_or_default();
            let install_command = self
                .outcome
                .as_ref()
                .map(|outcome| outcome.install_command.clone())
                .unwrap_or_default();

            egui::TopBottomPanel::bottom("result").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(texts.result());
                    for artifact in &artifacts {
                        ui.monospace(artifact);
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    if ui.button(texts.open_dir()).clicked() {
                        self.sync_output_dir();
                        if let Err(error) = Command::new("xdg-open").arg(&self.output_dir).spawn() {
                            self.error =
                                Some(texts.open_folder_error().replace("{}", &error.to_string()));
                        }
                    }
                    if ui.button(texts.save_recipe()).clicked() {
                        ctx.copy_text(recipe.clone());
                        self.hint = Some(texts.recipe_hint().to_string());
                    }
                    if ui.button(texts.install_package()).clicked() {
                        self.confirm_install = true;
                    }
                });

                if self.confirm_install {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(texts.confirm_heading());
                        let effective = install_launcher(&install_command);
                        ui.monospace(&effective);
                        if ui.button(texts.confirm_run()).clicked() {
                            self.run_confirmed_install(effective.clone());
                        }
                        if ui.button(texts.cancel()).clicked() {
                            self.confirm_install = false;
                        }
                    });
                }
            });
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some(texture) = &self.app_icon {
                    ui.add(
                        egui::Image::from_texture(texture)
                            .max_size(egui::vec2(38.0, 38.0))
                            .maintain_aspect_ratio(true),
                    );
                }
                ui.vertical(|ui| {
                    ui.heading("git2pkg");
                    ui.label(texts.subtitle());
                });
            });
            ui.separator();

            // Input block centered, badge dynamically centered in the remaining width.
            ui.horizontal(|ui| {
                let total_width = ui.available_width();
                let badge_size = egui::vec2(166.0, 68.0);
                let input_width = (total_width - 32.0 - badge_size.x).clamp(120.0, 820.0);
                let left_space = ((total_width - input_width - badge_size.x) / 2.0).max(0.0);
                ui.add_space(left_space);
                let control = ui.allocate_ui_with_layout(
                    egui::vec2(input_width, ui.available_height()),
                    egui::Layout::top_down(egui::Align::Center),
                    |ui| {
                        ui.group(|ui| {
                            // Two clean columns: every input field and both
                            // dropdowns end on one right line, the action
                            // buttons share one fixed width to their right.
                            let form_width = ui.available_width();
                            let label_area = 130.0_f32;
                            // Wide enough for the longest translation of the
                            // build and browse buttons.
                            let action_area = 168.0_f32;
                            let spacing = ui.spacing().item_spacing.x;
                            let control_area = (form_width - label_area - spacing).max(140.0);
                            let field_width = (control_area - action_area - spacing).max(90.0);
                            // A text edit paints its desired width plus the
                            // frame margin; the margin is set explicitly, so
                            // the painted width equals `field_width` exactly.
                            let text_margin = egui::Margin::symmetric(4, 2);
                            let text_padding = text_margin.sum().x;

                            // Row 1: repository URL + build button flush right.
                            let url_id = egui::Id::new("repo-url");
                            let url_menu_id = egui::Id::new("repo-url-context-menu");
                            let secondary_pressed =
                                ui.input(|input| input.pointer.secondary_pressed());
                            let secondary_clicked =
                                ui.input(|input| input.pointer.secondary_clicked());
                            let pointer_pos = ui.input(|input| input.pointer.latest_pos());
                            form_row(ui, label_area, control_area, texts.repo_url(), |ui| {
                                let pasted_now = ui.input(|input| {
                                    input
                                        .events
                                        .iter()
                                        .any(|event| matches!(event, egui::Event::Paste(_)))
                                });
                                let clear_width = 24.0_f32;
                                let url_field_width =
                                    (field_width - clear_width - spacing - text_padding).max(100.0);
                                let mut response_slot = None;
                                let mut clear_clicked = false;
                                ui.allocate_ui_with_layout(
                                    egui::vec2(field_width, ui.available_height()),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        response_slot = Some(
                                            ui.add(
                                                egui::TextEdit::singleline(&mut self.url)
                                                    .id(url_id)
                                                    .hint_text(texts.repo_hint())
                                                    .margin(text_margin)
                                                    .desired_width(url_field_width),
                                            ),
                                        );
                                        clear_clicked = ui
                                            .add_enabled(
                                                !self.building && !self.url.is_empty(),
                                                egui::Button::new(
                                                    egui::RichText::new("×").size(15.0),
                                                )
                                                .frame(false)
                                                .min_size(egui::vec2(
                                                    clear_width,
                                                    ui.spacing().interact_size.y,
                                                )),
                                            )
                                            .on_hover_text(texts.clear_url())
                                            .clicked();
                                    },
                                );
                                let Some(url_response) = response_slot else {
                                    return;
                                };
                                let mut state = egui::TextEdit::load_state(ui.ctx(), url_id)
                                    .unwrap_or_default();
                                let state_range = state.cursor.char_range();
                                let popup_open = egui::Popup::is_id_open(ui.ctx(), url_menu_id);
                                let menu_open =
                                    secondary_pressed || secondary_clicked || popup_open;
                                if !menu_open {
                                    if let Some(range) = state.cursor.char_range() {
                                        if range.primary != range.secondary {
                                            self.last_url_selection = Some(range);
                                        } else if url_response.clicked() || url_response.has_focus()
                                        {
                                            self.last_url_selection = None;
                                        }
                                    }
                                } else if let Some(saved) = self.last_url_selection {
                                    state.cursor.set_char_range(Some(saved));
                                    state.store(ui.ctx(), url_id);
                                }
                                // TextEdit can consume secondary_clicked; open globally.
                                if secondary_clicked {
                                    let over_url = pointer_pos
                                        .map(|pos| url_response.rect.contains(pos))
                                        .unwrap_or_else(|| url_response.hovered());
                                    if over_url {
                                        egui::Popup::open_id(ui.ctx(), url_menu_id);
                                    }
                                }
                                if clear_clicked {
                                    self.url.clear();
                                    url_response.request_focus();
                                }
                                // Linux: middle click pastes the primary selection.
                                if !self.building
                                    && self.engine_available
                                    && url_response.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    self.start_build();
                                }
                                let middle_pasted = url_response.middle_clicked();
                                if middle_pasted {
                                    if let Some(clipboard) = self.clipboard.as_mut() {
                                        if let Ok(text) = clipboard
                                            .get()
                                            .clipboard(arboard::LinuxClipboardKind::Primary)
                                            .text()
                                        {
                                            self.url.push_str(&text);
                                        }
                                    }
                                }
                                // After paste, put the cursor cleanly at the end of the URL.
                                if pasted_now || middle_pasted {
                                    let end = egui::text::CCursor::new(self.url.chars().count());
                                    store_text_cursor(
                                        ui.ctx(),
                                        url_id,
                                        egui::text::CCursorRange::one(end),
                                    );
                                }
                                if egui::Popup::is_id_open(ui.ctx(), url_menu_id) {
                                    let texts = self.texts();
                                    let mut url_value = self.url.clone();
                                    let mut saved_selection = self
                                        .last_url_selection
                                        .or(state_range)
                                        .unwrap_or_else(|| {
                                            egui::text::CCursorRange::one(egui::text::CCursor::new(
                                                url_value.chars().count(),
                                            ))
                                        });
                                    let has_selection =
                                        saved_selection.primary != saved_selection.secondary;
                                    let paste_text = if self.building {
                                        None
                                    } else {
                                        read_clipboard_text(&mut self.clipboard)
                                    };
                                    egui::Popup::context_menu(&url_response)
                                        .id(url_menu_id)
                                        .show(|ui| {
                                            if ui
                                                .add_enabled(
                                                    paste_text.is_some(),
                                                    egui::Button::new(texts.context_paste()),
                                                )
                                                .clicked()
                                            {
                                                if let Some(text) = paste_text.clone() {
                                                    let (new_url, cursor) = replace_text_in_range(
                                                        &url_value,
                                                        Some(saved_selection),
                                                        &text,
                                                    );
                                                    url_value = new_url;
                                                    saved_selection = egui::text::CCursorRange::one(
                                                        egui::text::CCursor::new(cursor),
                                                    );
                                                    store_text_cursor(
                                                        ui.ctx(),
                                                        url_id,
                                                        saved_selection,
                                                    );
                                                }
                                                egui::Popup::close_id(ui.ctx(), url_menu_id);
                                            }
                                            if ui
                                                .add_enabled(
                                                    has_selection && !self.building,
                                                    egui::Button::new(texts.context_cut()),
                                                )
                                                .clicked()
                                            {
                                                if let Some(selected) = selected_text_from_range(
                                                    Some(saved_selection),
                                                    &url_value,
                                                ) {
                                                    ui.ctx().copy_text(selected);
                                                    let (new_url, cursor) = replace_text_in_range(
                                                        &url_value,
                                                        Some(saved_selection),
                                                        "",
                                                    );
                                                    url_value = new_url;
                                                    saved_selection = egui::text::CCursorRange::one(
                                                        egui::text::CCursor::new(cursor),
                                                    );
                                                    store_text_cursor(
                                                        ui.ctx(),
                                                        url_id,
                                                        saved_selection,
                                                    );
                                                }
                                                egui::Popup::close_id(ui.ctx(), url_menu_id);
                                            }
                                            if ui
                                                .add_enabled(
                                                    has_selection,
                                                    egui::Button::new(texts.context_copy()),
                                                )
                                                .clicked()
                                            {
                                                if let Some(selected) = selected_text_from_range(
                                                    Some(saved_selection),
                                                    &url_value,
                                                ) {
                                                    ui.ctx().copy_text(selected);
                                                }
                                                egui::Popup::close_id(ui.ctx(), url_menu_id);
                                            }
                                            if ui.button(texts.context_select_all()).clicked() {
                                                saved_selection = egui::text::CCursorRange::two(
                                                    egui::text::CCursor::new(0),
                                                    egui::text::CCursor::new(
                                                        url_value.chars().count(),
                                                    ),
                                                );
                                                store_text_cursor(
                                                    ui.ctx(),
                                                    url_id,
                                                    saved_selection,
                                                );
                                                egui::Popup::close_id(ui.ctx(), url_menu_id);
                                            }
                                        });
                                    self.url = url_value;
                                    self.last_url_selection = Some(saved_selection);
                                }
                                ui.allocate_ui_with_layout(
                                    egui::vec2(action_area, ui.available_height()),
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let size = egui::vec2(action_area, 0.0);
                                        if self.cancelling {
                                            ui.add_enabled(
                                                false,
                                                egui::Button::new(texts.cancelling_build())
                                                    .min_size(size),
                                            );
                                        } else if self.building {
                                            let cancel = egui::Button::new(
                                                egui::RichText::new(texts.cancel_build())
                                                    .color(egui::Color32::from_rgb(220, 60, 60)),
                                            )
                                            .min_size(size);
                                            if ui.add(cancel).clicked() {
                                                self.cancel_build();
                                            }
                                        } else if ui
                                            .add_enabled(
                                                self.engine_available,
                                                egui::Button::new(texts.build_start())
                                                    .min_size(size),
                                            )
                                            .clicked()
                                        {
                                            self.start_build();
                                        }
                                    },
                                );
                            });

                            // Row 2: smart target format dropdown (without standalone binary).
                            form_row(ui, label_area, control_area, texts.target_format(), |ui| {
                                let effective_family = effective_target_family(
                                    self.target_distro,
                                    &self.target_image,
                                    &self.distro.family,
                                );
                                let extension = match effective_family {
                                    DistroFamily::Arch => ".pkg.tar.zst",
                                    DistroFamily::Debian => ".deb",
                                    DistroFamily::Fedora | DistroFamily::Suse => ".rpm",
                                    // No package format is known; the label
                                    // below says so instead of promising Arch.
                                    DistroFamily::Unknown => "",
                                };
                                let auto_label = if effective_family == DistroFamily::Unknown {
                                    texts.target_auto_unsupported(self.distro.label())
                                } else {
                                    texts.target_auto(extension, &self.distro.name)
                                };
                                let selected = match self.target_distro {
                                    TargetDistro::Auto => auto_label.clone(),
                                    TargetDistro::Arch => texts.target_arch().to_string(),
                                    TargetDistro::Debian => texts.target_debian().to_string(),
                                    TargetDistro::Ubuntu => texts.target_debian().to_string(),
                                    TargetDistro::Fedora => texts.target_fedora().to_string(),
                                    TargetDistro::Suse => texts.target_suse().to_string(),
                                };
                                let previous_target = self.target_distro;
                                // Right-aligned: the dropdown shares the right
                                // line with the buttons, whatever its width.
                                // Same width as the input fields: both
                                // dropdowns end on the field column.
                                ui.allocate_ui_with_layout(
                                    egui::vec2(field_width, ui.available_height()),
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        egui::ComboBox::from_id_salt("target-distro")
                                            .selected_text(selected)
                                            .width(field_width)
                                            .wrap_mode(egui::TextWrapMode::Truncate)
                                            .show_ui(ui, |ui| {
                                                ui.selectable_value(
                                                    &mut self.target_distro,
                                                    TargetDistro::Auto,
                                                    auto_label,
                                                );
                                                ui.selectable_value(
                                                    &mut self.target_distro,
                                                    TargetDistro::Arch,
                                                    texts.target_arch(),
                                                );
                                                let debian_selected = matches!(
                                                    self.target_distro,
                                                    TargetDistro::Debian | TargetDistro::Ubuntu
                                                );
                                                if ui
                                                    .selectable_label(
                                                        debian_selected,
                                                        texts.target_debian(),
                                                    )
                                                    .clicked()
                                                {
                                                    self.target_distro = debian_entry_target(
                                                        self.ubuntu_host,
                                                        &self.target_image,
                                                    );
                                                }
                                                ui.selectable_value(
                                                    &mut self.target_distro,
                                                    TargetDistro::Fedora,
                                                    texts.target_fedora(),
                                                );
                                                ui.selectable_value(
                                                    &mut self.target_distro,
                                                    TargetDistro::Suse,
                                                    texts.target_suse(),
                                                );
                                            });
                                    },
                                );
                                if self.target_distro != previous_target {
                                    // Format and release must not contradict each other: a release
                                    // from another family is discarded.
                                    if let Some((image_distro, _)) =
                                        crate::core::distro::parse_target(self.target_image.trim())
                                    {
                                        if image_distro != TargetDistro::Auto
                                            && image_distro.family(&self.distro.family)
                                                != self.target_distro.family(&self.distro.family)
                                        {
                                            self.target_image.clear();
                                            self.persist_settings();
                                        }
                                    }
                                    if is_foreign_target(self.target_distro, &self.distro.family) {
                                        self.cross_build_dialog = true;
                                    }
                                }
                            });

                            // Row 2b: target release image, free text plus presets.
                            form_row(ui, label_area, control_area, texts.target_release(), |ui| {
                                let hint = texts.target_release_auto().to_string();
                                let presets_label = texts.release_presets().to_string();
                                let preset_width = 96.0_f32;
                                let release_width =
                                    (field_width - preset_width - spacing).max(100.0);
                                let previous = self.target_image.clone();
                                let label = crate::core::distro::target_image_label(
                                    self.target_image.trim(),
                                )
                                .to_string();
                                let response = ui
                                    .add_sized(
                                        egui::vec2(release_width, ui.spacing().interact_size.y),
                                        egui::TextEdit::singleline(&mut self.target_image)
                                            .hint_text(hint),
                                    )
                                    .on_hover_text(label);
                                let mut chosen: Option<&'static str> = None;
                                ui.menu_button(presets_label, |ui| {
                                    for (image, label) in
                                        crate::core::distro::target_presets().iter()
                                    {
                                        if ui.button(format!("{label} ({image})")).clicked() {
                                            chosen = Some(image);
                                            ui.close();
                                        }
                                    }
                                });
                                if let Some(image) = chosen {
                                    self.target_image = image.to_string();
                                }
                                // A valid image is adopted as soon as it is
                                // complete; an invalid one is reported once the
                                // field loses focus, not on every keystroke.
                                if self.target_image != previous {
                                    let parsed =
                                        crate::core::distro::parse_target(self.target_image.trim())
                                            .is_some();
                                    if parsed || response.lost_focus() {
                                        self.apply_target_release();
                                    }
                                }
                            });

                            // Permanent hint: the target is a foreign distribution.
                            let target_family = effective_target_family(
                                self.target_distro,
                                &self.target_image,
                                &self.distro.family,
                            );
                            if target_family != self.distro.family {
                                let name = match target_family {
                                    DistroFamily::Arch => "Arch Linux / CachyOS",
                                    DistroFamily::Debian => "Debian / Ubuntu / Linux Mint",
                                    DistroFamily::Fedora => "Fedora / RHEL",
                                    DistroFamily::Suse => "openSUSE",
                                    DistroFamily::Unknown => "Linux",
                                };
                                ui.horizontal_wrapped(|ui| {
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(label_area, ui.available_height()),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.label("");
                                        },
                                    );
                                    ui.colored_label(
                                        ui.visuals().warn_fg_color,
                                        texts.cross_build_notice(name),
                                    );
                                });
                            }

                            // A target below the tested matrix only warns: the
                            // build still runs, it may fail on its toolchain.
                            let effective_image = crate::core::distro::effective_image(
                                &self.distro,
                                self.target_distro,
                                &self.target_image,
                            );
                            if crate::core::distro::outside_support_matrix(&effective_image) {
                                ui.horizontal_wrapped(|ui| {
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(label_area, ui.available_height()),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.label("");
                                        },
                                    );
                                    ui.colored_label(
                                        ui.visuals().warn_fg_color,
                                        texts
                                            .target_outside_matrix()
                                            .replace("{}", &effective_image),
                                    );
                                });
                            }

                            // Row 3: output folder + change button flush right.
                            form_row(ui, label_area, control_area, texts.output_folder(), |ui| {
                                let folder_response = ui.add(
                                    egui::TextEdit::singleline(&mut self.output_dir_text)
                                        .margin(text_margin)
                                        .desired_width(field_width - text_padding),
                                );
                                if folder_response.middle_clicked() {
                                    if let Some(clipboard) = self.clipboard.as_mut() {
                                        if let Ok(text) = clipboard
                                            .get()
                                            .clipboard(arboard::LinuxClipboardKind::Primary)
                                            .text()
                                        {
                                            self.output_dir_text.push_str(&text);
                                            self.sync_output_dir();
                                        }
                                    }
                                }
                                ui.allocate_ui_with_layout(
                                    egui::vec2(action_area, ui.available_height()),
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let button = egui::Button::new(texts.browse())
                                            .min_size(egui::vec2(action_area, 0.0));
                                        if ui.add(button).clicked() {
                                            if let Some(folder) =
                                                rfd::FileDialog::new().pick_folder()
                                            {
                                                self.output_dir = folder.clone();
                                                self.output_dir_text =
                                                    folder.to_string_lossy().into_owned();
                                                self.persist_settings();
                                            }
                                        }
                                    },
                                );
                            });

                            // Build options are detected when a build starts and
                            // shown in a popup; the form keeps no permanent
                            // option fields.
                            ui.horizontal_wrapped(|ui| {
                                if ui
                                    .add_enabled(
                                        !self.building
                                            && self.engine_available
                                            && self.option_dialog.is_none(),
                                        egui::Button::new(texts.check_requirements()),
                                    )
                                    .on_hover_text(
                                        "Read the project's declared minimum versions and \
                                         compare them with the target image.",
                                    )
                                    .clicked()
                                {
                                    self.start_preflight();
                                }
                            });
                        });
                    },
                );
                let row_height = control.response.rect.height();
                let badge_width = (total_width - left_space - input_width).max(badge_size.x);
                ui.allocate_ui_with_layout(
                    egui::vec2(badge_width, row_height),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        let available = ui.available_size();
                        ui.add_space(((available.y - badge_size.y).max(0.0)) * 0.5);
                        ui.horizontal(|ui| {
                            ui.add_space(((available.x - badge_size.x).max(0.0)) * 0.5);
                            if let Some(texture) = &self.linux_badge {
                                ui.add(
                                    egui::Image::from_texture(texture)
                                        .max_size(badge_size)
                                        .maintain_aspect_ratio(true),
                                );
                            }
                        });
                    },
                );
            });

            if !self.engine_available {
                let auto = self.engine_mode == EngineMode::Auto;
                let engine_name = self.engine.label();
                let title = if auto {
                    texts.engine_missing_title().to_string()
                } else {
                    texts.engine_selected_missing_title(engine_name)
                };
                let message = if auto {
                    texts.engine_missing_text().to_string()
                } else {
                    texts.engine_selected_missing_text(engine_name)
                };
                let package = if auto {
                    "podman"
                } else if self.engine == ContainerEngine::Docker
                    && self.distro.family == DistroFamily::Debian
                {
                    "docker.io"
                } else {
                    self.engine.binary()
                };
                let mut install_command = match self.distro.family {
                    DistroFamily::Arch => format!("sudo pacman -S {}", package),
                    DistroFamily::Debian => format!("sudo apt install {}", package),
                    DistroFamily::Fedora => format!("sudo dnf install {}", package),
                    DistroFamily::Suse => format!("sudo zypper install {}", package),
                    // No package manager is known for this host: a command
                    // guessed from another distribution would be wrong.
                    DistroFamily::Unknown => match self.engine {
                        ContainerEngine::Podman => "https://podman.io/docs/installation",
                        ContainerEngine::Docker => "https://docs.docker.com/engine/install/",
                    }
                    .to_string(),
                };
                if !auto
                    && self.engine == ContainerEngine::Docker
                    && self.distro.family != DistroFamily::Unknown
                {
                    install_command.push_str(" && sudo systemctl enable --now docker");
                }
                let ubuntu_like =
                    self.distro.family == DistroFamily::Debian && self.distro.id != "debian";
                let fill = if self.theme_mode.is_dark() {
                    egui::Color32::from_rgb(70, 35, 30)
                } else {
                    egui::Color32::from_rgb(255, 235, 230)
                };
                egui::Frame::NONE
                    .fill(fill)
                    .stroke(egui::Stroke::new(
                        1.0_f32,
                        egui::Color32::from_rgb(200, 80, 60),
                    ))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.strong(title.as_str());
                        ui.label(message.as_str());
                        ui.horizontal(|ui| {
                            ui.monospace(install_command.as_str());
                            if ui.button(texts.copy()).clicked() {
                                ctx.copy_text(install_command.clone());
                            }
                        });
                        if package == "podman" && ubuntu_like {
                            ui.label(texts.engine_universe_hint());
                        }
                    });
            }

            // Toolbar directly above the log, but outside the ScrollArea:
            // so it stays visible even with long logs and in case of an error.
            ui.horizontal(|ui| {
                ui.strong(texts.live_log());
                if ui.button(texts.copy_log()).clicked() {
                    ctx.copy_text(self.full_log_text());
                }
                if ui
                    .add_enabled(!self.log.is_empty(), egui::Button::new(texts.save_log()))
                    .clicked()
                {
                    let log_text = self.full_log_text();
                    let mut dialog = rfd::FileDialog::new()
                        .set_file_name(suggested_log_filename(self.build_attempt, &self.url))
                        .add_filter("Log files", &["log", "txt"]);
                    if let Some(dir) = &self.last_log_dir {
                        dialog = dialog.set_directory(dir);
                    }
                    if let Some(path) = dialog.save_file() {
                        match fs::write(&path, log_text.as_bytes()) {
                            Ok(()) => {
                                self.last_log_dir = path.parent().map(Path::to_path_buf);
                                self.manual_log_saved_attempt = Some(self.build_attempt);
                                self.persist_settings();
                                self.hint = Some(
                                    texts.log_saved().replace("{}", &path.display().to_string()),
                                );
                            }
                            Err(error) => {
                                let message =
                                    texts.log_save_failed().replace("{}", &error.to_string());
                                self.note_log(&format!("[warn] {message}"));
                                self.error = Some(message);
                            }
                        }
                    }
                }
                if self.building
                    && !self.log_at_bottom
                    && ui.button(texts.log_jump_to_end()).clicked()
                {
                    self.log_jump_to_end = true;
                }
            });
            ui.separator();

            // The log uses the remaining space dynamically; the lower
            // panels are therefore never covered or cut off.
            if self.log_snapshot != self.log {
                self.log_snapshot = self.log.clone();
            }
            let dark = self.theme_mode.is_dark();
            let log_height = ui.available_height().max(120.0);
            let log_id = egui::Id::new("live-log-text");
            let log_menu_id = egui::Id::new("live-log-context-menu");
            let selection_dragging = ui.input(|input| input.pointer.primary_down())
                && (self.log_hovered
                    || egui::TextEdit::load_state(ctx, log_id)
                        .and_then(|state| state.cursor.char_range())
                        .map(|range| range.primary != range.secondary)
                        .unwrap_or(false));
            let secondary_pressed = ui.input(|input| input.pointer.secondary_pressed());
            let secondary_clicked = ui.input(|input| input.pointer.secondary_clicked());
            let pointer_pos = ui.input(|input| input.pointer.latest_pos());
            let mut log_hovered = false;
            let scroll_output = egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(self.building && !selection_dragging)
                .max_height(log_height)
                .show(ui, |ui| {
                    // Read-only TextEdit: full text selection with mouse, double-click
                    // and Ctrl+C/context menu, without the content being editable.
                    let mut log_buffer = ReadOnlyText(&self.log_snapshot);
                    let response = ui.add(
                        egui::TextEdit::multiline(&mut log_buffer)
                            .id(log_id)
                            .frame(false)
                            .desired_width(f32::INFINITY)
                            .font(egui::FontId::monospace(13.0))
                            .text_color(log_line_color("", dark)),
                    );
                    log_hovered = response.hovered();

                    // Keep scrolling at the visible edges while dragging a selection.
                    // The reference is the viewport, not the (potentially very tall)
                    // text area. Positive Y values move the content down
                    // (further up in the log), negative values up.
                    if selection_dragging {
                        let view = ui.clip_rect();
                        let pointer = ui
                            .input(|input| input.pointer.interact_pos())
                            .or_else(|| ui.input(|input| input.pointer.latest_pos()));
                        if let Some(pos) = pointer {
                            let edge = 28.0_f32;
                            let delta_y = if pos.y <= view.top() + edge {
                                14.0
                            } else if pos.y >= view.bottom() - edge {
                                -14.0
                            } else {
                                0.0
                            };
                            if delta_y != 0.0 {
                                ui.scroll_with_delta_animation(
                                    egui::vec2(0.0, delta_y),
                                    egui::style::ScrollAnimation::none(),
                                );
                                ui.ctx().request_repaint();
                            }
                        }
                    }

                    let mut state =
                        egui::TextEdit::load_state(ui.ctx(), response.id).unwrap_or_default();
                    let popup_open = egui::Popup::is_id_open(ui.ctx(), log_menu_id);
                    let menu_open = secondary_pressed || secondary_clicked || popup_open;
                    if !menu_open {
                        if let Some(range) = state.cursor.char_range() {
                            if range.primary != range.secondary {
                                self.last_log_selection = Some(range);
                            } else if response.clicked() {
                                self.last_log_selection = None;
                            }
                        }
                    } else if let Some(saved) = self.last_log_selection {
                        state.cursor.set_char_range(Some(saved));
                        state.store(ui.ctx(), response.id);
                    }

                    // `TextEdit` can consume secondary_clicked; so open the
                    // popup explicitly based on the global pointer event.
                    if secondary_clicked {
                        let over_log = pointer_pos
                            .map(|pos| response.rect.contains(pos))
                            .unwrap_or_else(|| response.hovered());
                        if over_log {
                            egui::Popup::open_id(ui.ctx(), log_menu_id);
                        }
                    }

                    let mut saved_selection = self.last_log_selection;
                    let has_selection = saved_selection
                        .map(|range| range.primary != range.secondary)
                        .unwrap_or(false);
                    if egui::Popup::is_id_open(ui.ctx(), log_menu_id) {
                        let texts = self.texts();
                        let snapshot = self.log_snapshot.clone();
                        egui::Popup::context_menu(&response)
                            .id(log_menu_id)
                            .show(|ui| {
                                if ui
                                    .add_enabled(
                                        has_selection,
                                        egui::Button::new(texts.context_copy()),
                                    )
                                    .clicked()
                                {
                                    if let Some(selected) =
                                        selected_text_from_range(saved_selection, &snapshot)
                                    {
                                        ui.ctx().copy_text(selected);
                                    }
                                    egui::Popup::close_id(ui.ctx(), log_menu_id);
                                }
                                if ui.button(texts.context_select_all()).clicked() {
                                    let range = egui::text::CCursorRange::two(
                                        egui::text::CCursor::new(0),
                                        egui::text::CCursor::new(snapshot.chars().count()),
                                    );
                                    saved_selection = Some(range);
                                    let mut menu_state =
                                        egui::TextEdit::load_state(ui.ctx(), response.id)
                                            .unwrap_or_default();
                                    menu_state.cursor.set_char_range(Some(range));
                                    menu_state.store(ui.ctx(), response.id);
                                    egui::Popup::close_id(ui.ctx(), log_menu_id);
                                }
                            });
                        self.last_log_selection = saved_selection;
                    }
                    if self.building {
                        let dim = if dark {
                            egui::Color32::from_gray(150)
                        } else {
                            egui::Color32::from_gray(110)
                        };
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.colored_label(dim, self.texts().build_running());
                        });
                    }
                    // "To end" jumps to the current end of the log and thereby
                    // re-enables automatic following.
                    if self.log_jump_to_end {
                        self.log_jump_to_end = false;
                        ui.scroll_to_rect_animation(
                            ui.min_rect(),
                            Some(egui::Align::BOTTOM),
                            egui::style::ScrollAnimation::none(),
                        );
                    }
                });
            self.log_hovered = log_hovered;
            let max_offset =
                (scroll_output.content_size.y - scroll_output.inner_rect.height()).max(0.0);
            self.log_at_bottom = scroll_output.state.offset.y >= max_offset - 2.0;
            let primary_text =
                selected_text_from_range(self.last_log_selection, &self.log_snapshot);
            match primary_text {
                Some(text) if self.last_primary_selection.as_deref() != Some(text.as_str()) => {
                    publish_primary_selection(&text);
                    self.last_primary_selection = Some(text);
                }
                None => self.last_primary_selection = None,
                _ => {}
            }
            ui.add_space(2.0);
        });
    }
}

/// Derive progress from real log signals, monotonic and never backwards.
/// Progress by phases of the current attempt, not by global
/// numbers from strategy or round information (`1/5` must never mean 95 %).
fn log_line_color(line: &str, dark: bool) -> egui::Color32 {
    let lower = line.to_ascii_lowercase();
    if line.starts_with("[err]")
        || lower.contains("error:")
        || lower.contains("cmake error")
        || lower.contains("fatal error:")
        || lower.contains("command not found")
        || lower.contains("exit code")
    {
        if dark {
            egui::Color32::from_rgb(255, 120, 120)
        } else {
            egui::Color32::from_rgb(190, 30, 30)
        }
    } else if line.starts_with("[warn]") {
        if dark {
            egui::Color32::from_rgb(255, 190, 80)
        } else {
            egui::Color32::from_rgb(170, 100, 0)
        }
    } else if line.starts_with("[learn]") {
        if dark {
            egui::Color32::from_rgb(80, 210, 100)
        } else {
            egui::Color32::from_rgb(0, 140, 0)
        }
    } else if dark {
        egui::Color32::from_gray(210)
    } else {
        egui::Color32::from_gray(35)
    }
}

#[cfg(test)]
mod install_launcher_tests {
    use super::install_launcher_with;

    #[test]
    fn sudo_becomes_pkexec() {
        assert_eq!(
            install_launcher_with("sudo pacman -U /tmp/app.pkg.tar.zst", true, None),
            "pkexec pacman -U /tmp/app.pkg.tar.zst"
        );
    }

    #[test]
    fn without_pkexec_in_terminal() {
        let command =
            install_launcher_with("sudo apt install /tmp/app.deb", false, Some("konsole"));
        assert!(command.starts_with("konsole -e sh -c '"), "{command}");
        assert!(
            command.contains("sudo apt install /tmp/app.deb"),
            "{command}"
        );
    }

    #[test]
    fn commands_without_sudo_stay_unchanged() {
        assert_eq!(
            install_launcher_with("echo hello", true, Some("konsole")),
            "echo hello"
        );
    }

    #[test]
    fn without_helper_the_command_remains() {
        assert_eq!(
            install_launcher_with("sudo pacman -U /tmp/x", false, None),
            "sudo pacman -U /tmp/x"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(
        name: &str,
        source: &str,
        kind: BuildOptionKind,
        selected: bool,
        value: &str,
    ) -> BuildOption {
        BuildOption {
            name: name.to_string(),
            source: source.to_string(),
            description: String::new(),
            kind,
            selected,
            value: value.to_string(),
        }
    }

    #[test]
    fn cargo_feature_selection_preserves_defaults() {
        let options = vec![
            option(
                "alpha",
                "cargo",
                BuildOptionKind::Boolean { default: true },
                true,
                "",
            ),
            option(
                "beta",
                "cargo",
                BuildOptionKind::Boolean { default: true },
                true,
                "",
            ),
            option(
                "gamma",
                "cargo",
                BuildOptionKind::Boolean { default: false },
                false,
                "",
            ),
        ];
        assert_eq!(cargo_feature_selection(&options), (Vec::new(), false));

        let mut added = options.clone();
        added[2].selected = true;
        assert_eq!(
            cargo_feature_selection(&added),
            (vec!["gamma".to_string()], false)
        );

        let mut removed = options;
        removed[0].selected = false;
        assert_eq!(
            cargo_feature_selection(&removed),
            (vec!["beta".to_string()], true)
        );
    }

    #[test]
    fn option_defines_only_pass_changes() {
        let options = vec![
            option(
                "ENABLE_ALPHA",
                "cmake",
                BuildOptionKind::Boolean { default: false },
                true,
                "",
            ),
            option(
                "ENABLE_BETA",
                "cmake",
                BuildOptionKind::Boolean { default: true },
                true,
                "",
            ),
            option(
                "mode",
                "meson",
                BuildOptionKind::Choice {
                    choices: vec!["fast".to_string(), "small".to_string()],
                    default: "fast".to_string(),
                },
                false,
                "small",
            ),
            option(
                "prefix",
                "meson",
                BuildOptionKind::Text {
                    default: "/usr".to_string(),
                },
                false,
                "/usr",
            ),
        ];
        assert_eq!(
            option_defines(&options),
            vec!["ENABLE_ALPHA=ON".to_string(), "mode=small".to_string()]
        );
        let cargo = vec![option(
            "sqlite",
            "cargo",
            BuildOptionKind::Boolean { default: false },
            true,
            "",
        )];
        assert!(option_defines(&cargo).is_empty());
        assert!(safe_option_value("/opt/example-1.0"));
        assert!(!safe_option_value("/opt/example;rm"));
        assert!(safe_option_name("ENABLE_ALPHA"));
        assert!(!safe_option_name("ENABLE ALPHA"));
    }

    #[test]
    fn build_option_texts_exist_in_five_languages() {
        for lang in Language::ALL {
            let texts = Texts::new(lang);
            for text in [
                texts.build_options_title(),
                texts.build_options_project(),
                texts.build_options_refresh(),
                texts.build_options_loading(),
                texts.build_options_none(),
                texts.build_options_extra(),
                texts.build_options_skip_frontend(),
                texts.build_options_advanced(),
                texts.build_options_note(),
                texts.build_options_detection_failed(),
                texts.build_options_detection_fallback(),
                texts.build_options_cargo_group(),
                texts.build_options_cmake_group(),
                texts.build_options_meson_group(),
                texts.check_requirements(),
                texts.build_cancelled_hint(),
            ] {
                assert!(
                    !text.is_empty(),
                    "{} has an empty build option text",
                    lang.code()
                );
            }
        }
    }

    #[test]
    fn install_runs_refresh_and_install_with_one_privileged_call() {
        let debian = install_commands(
            &DistroFamily::Debian,
            Path::new("/tmp/example; touch x.deb"),
        );
        let script = debian
            .iter()
            .map(|command| shell_join_command(command))
            .collect::<Vec<_>>()
            .join(" ; ");
        assert!(script.contains("'apt-get' 'update'"), "{script}");
        assert!(script.contains("'apt-get' 'install' '-y'"), "{script}");
        assert!(script.contains("'/tmp/example; touch x.deb'"), "{script}");
    }

    #[test]
    fn arch_install_does_not_partially_upgrade_the_host() {
        let arch = install_commands(&DistroFamily::Arch, Path::new("/tmp/example.pkg.tar.zst"));
        assert_eq!(arch.len(), 1);
        assert_eq!(
            arch[0].join(" "),
            "pacman -U --noconfirm /tmp/example.pkg.tar.zst"
        );
        assert!(!arch.iter().flatten().any(|arg| arg == "-Sy"), "{arch:?}");

        let debian = install_commands(&DistroFamily::Debian, Path::new("/tmp/example.deb"));
        assert_eq!(debian.len(), 2);
        assert_eq!(debian[0].join(" "), "apt-get update");
        assert_eq!(debian[1].join(" "), "apt-get install -y /tmp/example.deb");

        let fedora = install_commands(&DistroFamily::Fedora, Path::new("/tmp/example.rpm"));
        assert_eq!(fedora.len(), 1);
        assert_eq!(
            fedora[0].join(" "),
            "dnf install -y --refresh /tmp/example.rpm"
        );

        let suse = install_commands(&DistroFamily::Suse, Path::new("/tmp/example.rpm"));
        assert_eq!(suse.len(), 2);
        assert_eq!(suse[0].join(" "), "zypper --non-interactive refresh");
        assert_eq!(
            suse[1].join(" "),
            "zypper --non-interactive install --allow-unsigned-rpm /tmp/example.rpm"
        );
    }

    #[test]
    fn a_download_failure_is_recognized_as_mirror_error() {
        assert!(looks_like_mirror_error(
            "error: failed retrieving file 'pkg' from mirror.example: 404"
        ));
        assert!(looks_like_mirror_error("Err:1 http://x 404 Not Found"));
        assert!(looks_like_mirror_error(
            "Could not resolve host: mirror.example"
        ));
        assert!(!looks_like_mirror_error(
            "error: failed to commit transaction (conflicting files)"
        ));
    }

    #[test]
    fn the_debian_entry_builds_for_ubuntu_on_ubuntu_based_hosts() {
        for id in ["ubuntu", "pop", "linuxmint", "lmde"] {
            assert!(is_ubuntu_family(id, ""), "{id}");
        }
        assert!(is_ubuntu_family(
            "example",
            "ID=example\nID_LIKE=\"ubuntu debian\"\n"
        ));
        assert!(!is_ubuntu_family("debian", "ID=debian\n"));
        assert!(!is_ubuntu_family("example", "ID_LIKE=debian\n"));

        assert_eq!(debian_entry_target(true, ""), TargetDistro::Ubuntu);
        assert_eq!(debian_entry_target(false, ""), TargetDistro::Debian);
        // An explicit release wins over the host.
        assert_eq!(debian_entry_target(true, "debian:13"), TargetDistro::Debian);
        assert_eq!(
            debian_entry_target(false, "ubuntu:24.04"),
            TargetDistro::Ubuntu
        );
        // A release of another family is discarded by the dropdown.
        assert_eq!(debian_entry_target(true, "fedora:45"), TargetDistro::Ubuntu);
    }

    #[test]
    fn log_filename_contains_repository_and_attempt() {
        let url = "https://example.invalid/sample-tool.git";
        assert_eq!(
            suggested_log_filename(1, url),
            "git2pkg-build-sample-tool-1.log"
        );
        assert_eq!(
            suggested_log_filename(3, url),
            "git2pkg-build-sample-tool-3.log"
        );
        assert_eq!(
            suggested_log_filename(0, url),
            "git2pkg-build-sample-tool-1.log"
        );
        // Without a usable URL the neutral fallback keeps the scheme intact.
        assert_eq!(suggested_log_filename(1, ""), "git2pkg-build-repo-1.log");
    }

    #[test]
    fn the_selection_key_changes_with_url_target_and_release() {
        let url = "https://example.invalid/sample-tool.git";
        let base = selection_key(url, TargetDistro::Arch, "");
        assert_eq!(base, selection_key(url, TargetDistro::Arch, ""));
        // Another repository: another project with other dependencies.
        assert_ne!(
            base,
            selection_key(
                "https://example.invalid/other-tool.git",
                TargetDistro::Arch,
                ""
            )
        );
        // Another target family: another package source.
        assert_ne!(base, selection_key(url, TargetDistro::Debian, ""));
        // Same family, another release: still another selection.
        assert_ne!(
            base,
            selection_key(url, TargetDistro::Arch, "archlinux:latest")
        );
    }

    #[test]
    fn log_numbering_stays_single_digit() {
        let dir = std::env::temp_dir().join(format!(
            "git2pkg-log-number-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let url = "https://example.invalid/sample-tool.git";
        let first = save_log_to(&dir, 1, url, "a").unwrap();
        let second = save_log_to(&dir, 1, url, "b").unwrap();
        let third = save_log_to(&dir, 1, url, "c").unwrap();
        assert!(first.ends_with("git2pkg-build-sample-tool-1.log"));
        assert!(second.ends_with("git2pkg-build-sample-tool-1-2.log"));
        assert!(third.ends_with("git2pkg-build-sample-tool-1-3.log"));
        assert!(!second.display().to_string().contains("-1-1"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_log_is_saved_without_collision() {
        let dir = std::env::temp_dir().join(format!(
            "git2pkg-log-save-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let url = "https://example.invalid/sample-tool.git";
        let first = save_log_to(&dir, 1, url, "first attempt").unwrap();
        let second = save_log_to(&dir, 1, url, "second attempt").unwrap();
        assert!(first.ends_with("git2pkg-build-sample-tool-1.log"));
        assert!(second.ends_with("git2pkg-build-sample-tool-1-2.log"));
        assert_eq!(fs::read_to_string(&first).unwrap(), "first attempt");
        assert_eq!(fs::read_to_string(&second).unwrap(), "second attempt");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn log_readonly_buffer_is_not_editable() {
        use egui::TextBuffer as _;
        let buffer = ReadOnlyText("first line\nsecond line\n");
        assert!(!buffer.is_mutable());
        assert_eq!(buffer.as_str(), "first line\nsecond line\n");
    }

    #[test]
    fn selected_log_text_is_copied_by_cursor_range() {
        let text = "alpha\nbeta\ngamma\n";
        let range = egui::text::CCursorRange::two(
            egui::text::CCursor::new(6),
            egui::text::CCursor::new(11),
        );
        assert_eq!(
            selected_text_from_range(Some(range), text).as_deref(),
            Some("beta\n")
        );
        let empty = egui::text::CCursorRange::one(egui::text::CCursor::new(3));
        assert_eq!(selected_text_from_range(Some(empty), text), None);
        assert_eq!(selected_text_from_range(None, text), None);
    }

    #[test]
    fn url_paste_replaces_selection_or_inserts_at_cursor() {
        let range =
            egui::text::CCursorRange::two(egui::text::CCursor::new(3), egui::text::CCursor::new(6));
        let (text, cursor) = replace_text_in_range("abcDEFghi", Some(range), "XY");
        assert_eq!(text, "abcXYghi");
        assert_eq!(cursor, 5);

        let cursor_range = egui::text::CCursorRange::one(egui::text::CCursor::new(1));
        let (text, cursor) = replace_text_in_range("éBC", Some(cursor_range), "X");
        assert_eq!(text, "éXBC");
        assert_eq!(cursor, 2);

        let (text, cursor) = replace_text_in_range("abc", None, "XY");
        assert_eq!(text, "abcXY");
        assert_eq!(cursor, 5);
    }

    #[test]
    fn log_error_lines_are_colored_red() {
        let red = log_line_color("[err] cargo: command not found", false);
        assert!(red.r() > 150 && red.g() < 80);
        let red2 = log_line_color("CMake Error at CMakeLists.txt:1", true);
        assert!(red2.r() > red2.g());
        let warn = log_line_color("[warn] package empty", false);
        assert!(warn.r() > warn.b());
        let learn = log_line_color("[learn] mapping stored", false);
        assert!(learn.g() > learn.r());
    }

    #[test]
    fn a_package_file_conflict_names_the_owner() {
        // Recorded from pacman, dpkg/apt, dnf and zypper with two packages that
        // ship the same file. The package names are neutral placeholders.
        let pacman = "error: failed to commit transaction (conflicting files)\n\
                      sample-app: /usr/bin/sample-app exists in filesystem (owned by old-sample-app)\n\
                      Errors occurred, no packages were upgraded.\n";
        let dpkg = "dpkg: error processing archive /tmp/sample-app.deb (--unpack):\n\
                    trying to overwrite '/usr/bin/sample-app', which is also in package old-sample-app (1.0)\n";
        let dnf = "Transaction failed: Rpm transaction failed.\n\
                   - file /usr/bin/sample-app from install of sample-app-2.0-1.noarch conflicts with file from package old-sample-app-1.0-1.noarch\n";
        let zypper = "Detected 1 file conflict:\n\n\
                      File /usr/bin/sample-app\n\
                        from install of\n\
                           sample-app-2.0-1.noarch (Plain RPM files cache)\n\
                        conflicts with file from package\n\
                           old-sample-app-1.0-1.noarch (@System)\n";
        assert_eq!(
            install_conflict_owner(pacman).as_deref(),
            Some("old-sample-app")
        );
        assert_eq!(
            install_conflict_owner(dpkg).as_deref(),
            Some("old-sample-app")
        );
        assert_eq!(
            install_conflict_owner(dnf).as_deref(),
            Some("old-sample-app-1.0-1.noarch")
        );
        assert_eq!(
            install_conflict_owner(zypper).as_deref(),
            Some("old-sample-app-1.0-1.noarch")
        );
        assert_eq!(
            install_conflict_owner("error: failed to commit transaction (conflicting files)\n"),
            None
        );
    }

    #[test]
    fn a_terminal_install_is_not_reported_as_a_finished_command() {
        assert!(runs_in_terminal(
            "konsole -e sh -c 'sudo pacman -U --noconfirm x'"
        ));
        assert!(runs_in_terminal(
            "gnome-terminal -- sh -c 'sudo apt install -y x'"
        ));
        assert!(!runs_in_terminal("pkexec pacman -U --noconfirm x"));
        assert!(!runs_in_terminal("sh -c 'sudo pacman -U --noconfirm x'"));
    }

    #[test]
    fn an_empty_option_dialog_is_skipped_only_when_there_is_nothing_to_choose() {
        // A Cargo/Go/Make project without declared options needs no popup.
        assert!(!option_dialog_needs_ui(&BuildSystem::Make, true, false));
        assert!(!option_dialog_needs_ui(&BuildSystem::Cargo, true, false));
        // Python frontend switch, CMake/Meson/Unknown manual field or real
        // options keep the popup.
        assert!(option_dialog_needs_ui(&BuildSystem::Cargo, true, true));
        assert!(option_dialog_needs_ui(&BuildSystem::CMake, true, false));
        assert!(option_dialog_needs_ui(&BuildSystem::Meson, true, false));
        assert!(option_dialog_needs_ui(&BuildSystem::Unknown, true, false));
        assert!(option_dialog_needs_ui(&BuildSystem::Make, false, false));
    }

    #[test]
    fn detects_only_system_packages_for_install_dialog() {
        assert!(is_system_package(Path::new(
            "/tmp/repo-1.0-1-x86_64.pkg.tar.zst"
        )));
        assert!(is_system_package(Path::new("/tmp/repo_1.0_amd64.deb")));
        assert!(is_system_package(Path::new("/tmp/repo-1.0-1.x86_64.rpm")));
        assert!(!is_system_package(Path::new("/tmp/repo")));
        assert!(!is_system_package(Path::new("/tmp/BUILD_LOG.txt")));
    }

    #[test]
    fn new_dialog_texts_exist_in_five_languages() {
        let mut seen = std::collections::HashSet::new();
        for lang in Language::ALL {
            let t = Texts::new(lang);
            for text in [
                t.install_success_title(),
                t.install_question(),
                t.install_now(),
                t.cleanup_body(),
                t.cleanup_delete_all(),
                t.cleanup_delete_artifacts(),
                t.cleanup_delete_nothing(),
                t.retry_failed_title(),
                t.retry_failed_question(),
                t.retry_failed_yes(),
                t.retry_failed_cancel(),
                t.build_running(),
            ] {
                assert!(!text.is_empty());
                assert!(seen.insert(format!("{:?}:{}", lang, text)));
            }
        }
    }
}
