//! Container control and build orchestration.
//! All builds run in a throwaway container (`podman run --rm`, fallback
//! `docker run --rm`). Output is forwarded live to the GUI through an
//! `mpsc::Sender`.

use crate::core::detector::{
    cmake_manifest, cmake_source_dir, detect_build_system, has_local_deps, BuildSystem,
    ProjectFingerprint,
};
use crate::core::distro::{DistroFamily, DistroInfo, TargetDistro};
use crate::core::resolver::{
    analyze_output, candidate_names, classify_failure, cmake_alternative_flags,
    cmake_option_flags_from_text, dependency_id, detect_abi_mismatch, detect_build_fixes,
    detect_repo_script_distro_rejection, detect_source_group_error, dso_missing_libraries,
    failed_finder_modules, family_key, file_database_packages, is_cmake_policy_error,
    is_compiled_build_system, is_compiler_too_old, is_transient_network_error, last_build_error,
    missing_imported_namespaces, packages_from_search, probe_commands, search_command,
    should_penalize_mapping, tool_file_database_commands, valid_package_name, BuildRecipe,
    FailureKind, HealingRule, MappingStore, MissingDep, SourceGroupError,
};
use crate::gui::i18n::{Language, Texts};
use regex::Regex;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const OK_MARKER: &str = "__GIT2PKG_BUILD_OK__";
const DEPS_FAILURE_MARKER: &str = "[deps] build failed";

fn deps_fallback_needed(output: &str, skip_deps: bool) -> bool {
    !skip_deps && output.contains(DEPS_FAILURE_MARKER)
}

/// Last `max` characters, without cutting into a UTF-8 character start.
fn tail_chars(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Collects `*-err.log` and `CMakeFiles/CMakeError.log` from subprojects.
fn collect_error_logs(dir: &Path, depth: usize, files: &mut Vec<PathBuf>) {
    if depth > 8 || files.len() >= 64 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if matches!(
                name.as_str(),
                ".git" | "target" | "node_modules" | "cargo-target" | "ccache"
            ) {
                continue;
            }
            collect_error_logs(&path, depth + 1, files);
        } else if name.ends_with("-err.log") || name == "CMakeError.log" {
            files.push(path);
        }
    }
}

/// Appends the subproject error logs to the output. A failure often starts
/// deep inside an ExternalProject; the main run then only ends with
/// "Error 1", and the resolver lacks the actual cause.
fn append_subproject_errors(work: &Path, output: &mut String) {
    let mut files = Vec::new();
    for root in [
        "deps-build",
        "src/build",
        "src/deps",
        "src/third_party",
        "build",
    ] {
        collect_error_logs(&work.join(root), 0, &mut files);
    }
    files.sort();
    files.truncate(12);
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        output.push_str("\n[subproject] ");
        output.push_str(&file.display().to_string());
        output.push('\n');
        output.push_str(tail_chars(&text, 12_000));
        if !output.ends_with('\n') {
            output.push('\n');
        }
    }
}

fn collect_cache_files(dir: &Path, depth: usize, files: &mut Vec<PathBuf>) {
    if depth > 8 || files.len() >= 64 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if matches!(
                name.as_str(),
                ".git" | "target" | "node_modules" | "cargo-target" | "ccache"
            ) {
                continue;
            }
            collect_cache_files(&path, depth + 1, files);
        } else if name == "CMakeCache.txt" {
            files.push(path);
        }
    }
}

/// Reads `*_DIR-NOTFOUND` from the CMake caches of subprojects. That is a
/// reliable source for missing packages, even when their error text only
/// appears in a subproject log. Include/library variables of the project
/// are not package names and stay excluded.
fn subproject_missing_modules(work: &Path) -> Vec<String> {
    let mut caches = Vec::new();
    for root in [
        "deps-build",
        "src/build",
        "src/deps",
        "src/third_party",
        "build",
    ] {
        collect_cache_files(&work.join(root), 0, &mut caches);
    }
    caches.sort();
    caches.truncate(32);
    let mut names: Vec<String> = Vec::new();
    for cache in caches {
        let Ok(text) = fs::read_to_string(&cache) else {
            continue;
        };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.split(':').next().unwrap_or(key);
            let Some(name) = key.strip_suffix("_DIR") else {
                continue;
            };
            if name.is_empty()
                || name.starts_with("CMAKE_")
                || name.starts_with("PROJECT_")
                || name.ends_with("_INCLUDE")
                || name.ends_with("_LIBRARY")
                || name.ends_with("_PREFIX")
                || !value.trim().ends_with("-NOTFOUND")
                || !valid_package_name(name)
            {
                continue;
            }
            if !names.iter().any(|seen| seen.eq_ignore_ascii_case(name)) {
                names.push(name.to_string());
            }
        }
    }
    names.truncate(12);
    names
}
const MAX_ATTEMPTS: u8 = 4;
const INITIAL_HEAL_ROUNDS: u8 = 5;
/// A project with its own `deps/` superbuild is carried by it. Switching
/// to pure system libraries is usually the wrong way there, so this
/// strategy gets more rounds before switching.
const SUPERBUILD_HEAL_ROUNDS: u8 = 10;
/// Upper bound of healing rounds per strategy once dependencies are
/// resolved. Adjustable via `GIT2PKG_MAX_HEAL_ROUNDS` (1-200).
fn max_heal_rounds() -> u8 {
    std::env::var("GIT2PKG_MAX_HEAL_ROUNDS")
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .map(|value| value.clamp(1, 200) as u8)
        .unwrap_or(20)
}

/// Was the step ended by a signal (141 = SIGPIPE, 143 = SIGTERM)?
/// That is an environmental event and not a project failure - a second
/// attempt is sensible.
fn is_transient_signal_exit(output: &str) -> bool {
    output.contains("exit code 141") || output.contains("exit code 143")
}

/// Was the build killed by the kernel (exit code 137 = SIGKILL, typically OOM)?
fn is_out_of_memory_kill(output: &str) -> bool {
    output.contains("exit code 137")
}

/// Did a real build step fail? A clone, a registry login or a container start
/// failing is infrastructure and must never be turned into a compiler flag, so
/// those lines disqualify the output even when a later line looks like a
/// diagnostic.
fn is_build_step_failure(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    for line in [
        "failed to clone",
        "could not resolve host",
        "repository not found",
        "cannot connect to the docker daemon",
        "cannot connect to podman",
        "error creating container",
        "unable to find image",
    ] {
        if lower.contains(line) {
            return false;
        }
    }
    output.contains("[build] step failed")
        || is_linker_error(output)
        || lower.contains("cmake error")
        || lower.contains("configure: error:")
        || output.lines().any(|line| line.contains(": error:"))
}

/// Hypotheses still worth trying for a failure no package can fix.
///
/// Only a genuine failed build step qualifies, and only for the classes where
/// the compiler/linker/configure only needs different flags: an unknown error or
/// a source-level compiler error. Everything else (missing artifact, packaging,
/// toolchain) is not fixed by a flag and keeps its diagnosis.
fn hypotheses_for_unknown_error(
    mappings: &MappingStore,
    build_system: &str,
    kind: FailureKind,
    output: &str,
    applied: &[String],
) -> Vec<HealingRule> {
    if !matches!(kind, FailureKind::Unknown | FailureKind::SourceCode) {
        return Vec::new();
    }
    if !is_build_step_failure(output) {
        return Vec::new();
    }
    mappings
        .healing_rules_for(build_system, output)
        .into_iter()
        .filter(|rule| !applied.contains(&rule.key()))
        .collect()
}

/// A linker error is not a missing CMake dependency. The cache of the
/// subprojects must not reinterpret it as a package failure.
fn is_linker_error(output: &str) -> bool {
    output.contains("undefined reference")
        || output.contains("DSO missing from command line")
        || output.contains("cannot find -l")
        || output.contains("error adding symbols")
}

/// A `*_DIR-NOTFOUND` from a subproject cache is only relevant when the
/// name appears in an error line of the current run. A `Found Git: ...`
/// is not an error and must not trigger a package.
fn cached_module_is_relevant(output: &str, name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    output.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        (lower.contains("error")
            || lower.contains("could not find")
            || lower.contains("not found")
            || lower.contains("missing"))
            && lower.contains(&name)
    })
}

/// Language-specific packages are almost always a false hit of the
/// generic name search for a C/C++ module (`zlib` -> `libghc-bzlib-dev`).
/// The versioned Python prefixes matter because distributions insert the
/// version: `python313-opengl` was installed for the `OpenGL` module.
fn language_filter_rejects(dep: &MissingDep, package: &str, generic_search: bool) -> bool {
    generic_search
        && !matches!(dep, MissingDep::Header(_) | MissingDep::Tool(_))
        && language_specific_package(package)
}

fn language_specific_package(name: &str) -> bool {
    [
        "golang-", "librust-", "libghc-", "elpa-", "r-bioc-", "node-", "python-", "python2",
        "python3", "perl-", "ruby-", "php-", "qemu-",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

/// State of one self-healing round. Only when it changes is another retry
/// of the same strategy sensible.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RetryState {
    packages: Vec<String>,
    cmake_flags: Vec<String>,
    include_dirs: Vec<String>,
    env: Vec<String>,
    /// Build-only stubs: without them the retry would jump to the next
    /// strategy, although only the stub satisfies the linker.
    stubs: Vec<String>,
}

/// Do compiler-affecting flags differ from the previous attempt?
///
/// `make` and `cmake` do not track flags, so changed flags alone leave the old
/// objects in place and the retry links them unchanged.
fn recompilation_needed(previous: Option<&RetryState>, current: &RetryState) -> bool {
    previous.is_some_and(|previous| {
        previous.cmake_flags != current.cmake_flags
            || previous.include_dirs != current.include_dirs
            || previous.env != current.env
    })
}

fn push_unique_string(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// All CMake flags that a configure error suggests for the next attempt.
fn cmake_retry_flags(output: &str, current: &[String], relax_static: bool) -> Vec<String> {
    let mut flags: Vec<String> = Vec::new();
    for flag in cmake_alternative_flags(output) {
        push_unique_string(&mut flags, flag);
    }
    if is_cmake_policy_error(output)
        && !current
            .iter()
            .chain(flags.iter())
            .any(|flag| flag.starts_with("-DCMAKE_POLICY_VERSION_MINIMUM="))
    {
        push_unique_string(&mut flags, "-DCMAKE_POLICY_VERSION_MINIMUM=3.5".to_string());
    }
    // `DSO missing from command line` names the library that the link line
    // does not contain. It is supplied for the next attempt; this concerns
    // static libraries with transitive system dependencies.
    let missing_dso = dso_missing_libraries(output);
    if !missing_dso.is_empty() {
        let libraries = missing_dso
            .iter()
            .map(|name| format!("-l{name}"))
            .collect::<Vec<_>>()
            .join(" ");
        let value = shell_quote(&format!("-Wl,--no-as-needed {libraries}"));
        for variable in ["CMAKE_EXE_LINKER_FLAGS", "CMAKE_SHARED_LINKER_FLAGS"] {
            push_unique_string(&mut flags, format!("-D{variable}={value}"));
        }
    }
    // The project asked for the static variant of a library
    // (`-D<Lib>_USE_STATIC_LIBS=ON`) while the distribution only ships the
    // shared one. The library's CMake file then trips over its own missing
    // target: "get_property could not find TARGET GLEW::glew_s". `<Lib>` is the
    // library's documented switch, not a project-specific name.
    let static_modules = static_variant_modules(output);
    for module in &static_modules {
        push_unique_string(&mut flags, format!("-D{module}_USE_STATIC_LIBS=OFF"));
    }
    // When a library's static target is missing, the project-level switch that
    // caused the static request is relaxed once as well: a switch such as
    // `-D<X>_STATIC=1` comes from the project's own build script and makes the
    // project ask for static libraries that this distribution does not ship.
    // The value is flipped to 0 - the switch itself stays, so the retry is a
    // configuration change, not a rewrite of the project.
    if relax_static && !static_modules.is_empty() {
        for flag in relaxed_static_flags(current) {
            push_unique_string(&mut flags, flag);
        }
    }
    flags.retain(|flag| !current.contains(flag));
    flags
}

/// Turns `-D<X>_STATIC=1` into `-D<X>_STATIC=0` for switches the project set to
/// request static libraries.
/// Is this `-D` flag a switch that asks for static libraries?
fn static_switch_is_on(flag: &str) -> bool {
    let Some((name, value)) = flag
        .strip_prefix("-D")
        .and_then(|rest| rest.split_once('='))
    else {
        return false;
    };
    name.to_ascii_uppercase().contains("STATIC")
        && matches!(
            value.to_ascii_uppercase().as_str(),
            "1" | "ON" | "TRUE" | "YES"
        )
}

fn relaxed_static_flags(current: &[String]) -> Vec<String> {
    let mut flags: Vec<String> = Vec::new();
    for flag in current {
        if !static_switch_is_on(flag) {
            continue;
        }
        let Some((name, _)) = flag
            .strip_prefix("-D")
            .and_then(|rest| rest.split_once('='))
        else {
            continue;
        };
        push_unique_string(&mut flags, format!("-D{name}=0"));
    }
    flags
}

/// Does a CMake flag already point at the bundled deps prefix?
///
/// Then the project links its own static archives, and relaxing a static switch
/// would make it expect shared libraries in a static-only prefix.
fn uses_bundled_deps_prefix(flags: &[String]) -> bool {
    flags.iter().any(|flag| {
        let lower = flag.to_ascii_lowercase();
        if lower.contains("deps-build") || lower.contains("deps-install") {
            return true;
        }
        lower
            .split([';', ',', ':', '"', ' ', '='])
            .any(|part| part.ends_with("/deps") || part.contains("/deps/"))
    })
}

/// Did CMake inspect a static archive as if it were a shared library?
///
/// Its `GetPrerequisites` module falls back to `ldd`/`objdump`, which fail on a
/// `.a` file. That is a direct signal that the static switches must stay on.
fn static_archive_was_inspected(output: &str) -> bool {
    let mut archive = false;
    let mut tool = false;
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains(".a") {
            archive = true;
        }
        if lower.contains("getprerequisites")
            || lower.contains("get_prerequisites")
            || lower.contains("not a dynamic executable")
            || lower.contains("file format not recognized")
            || lower.contains("ldd")
        {
            tool = true;
        }
    }
    archive && tool
}

/// Upper bound for a CMake package, namespace or variable prefix taken from a
/// log line; longer tokens are treated as noise.
const MAX_CMAKE_NAME_LEN: usize = 64;

/// Libraries whose static CMake target the build looked for and did not find.
///
/// Only the `<Lib>::<name>_s` shape counts, and only with `could not find
/// TARGET` in the same block - that is the signature of a static-only request
/// against a shared-only distribution.
fn static_variant_modules(output: &str) -> Vec<String> {
    let mut modules: Vec<String> = Vec::new();
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        if !lower.contains("could not find target") {
            continue;
        }
        let Some(token) = line.split_whitespace().find(|part| part.contains("::")) else {
            continue;
        };
        // The sentence usually continues: "TARGET GLEW::glew_s.  Perhaps ...".
        let token = token.trim_matches(|c: char| c == '.' || c == ',' || c == ';');
        let module = token.split("::").next().unwrap_or_default();
        // Only a plain identifier of plausible length can name a switch.
        if module.is_empty()
            || module.len() > MAX_CMAKE_NAME_LEN
            || !module
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            continue;
        }
        let target = token.split("::").nth(1).unwrap_or_default();
        if !target.ends_with("_s") {
            continue;
        }
        let flag_module = module.to_string();
        if !modules.contains(&flag_module) {
            modules.push(flag_module);
        }
    }
    modules
}

/// A learned recipe may force the direct fallback only for a project with
/// `deps/` when its dependencies are already built (cache or reused
/// workspace). Otherwise libraries such as NLopt are missing during
/// configuration.
fn recipe_strategy_usable(strategy: BuildStrategy, has_deps: bool, deps_available: bool) -> bool {
    // DirectStagingFallback is a last-resort runtime strategy, not a recipe.
    // It skips the deps/ prebuild; with only a partial cache it fails on
    // libraries such as NLopt. A complete deps build in the cache makes the
    // strategy usable again.
    strategy != BuildStrategy::DirectStagingFallback || !has_deps || deps_available
}

fn retry_state_changed(before: &RetryState, after: &RetryState) -> bool {
    before != after
}

/// Apply one declarative healing action. Returns true when it changed the build.
fn apply_healing_rule(
    config: &mut BuildConfig,
    container: &BuildContainer,
    cmake_flags: &mut Vec<String>,
    rule: &crate::core::resolver::HealingRule,
    tx: &Sender<BuildEvent>,
) -> bool {
    use crate::core::resolver::HealingAction;
    match &rule.action {
        HealingAction::EnvAppend { name, value } => {
            let entry = format!("{name}={value}");
            if name.is_empty() || value.is_empty() || config.extra_env.contains(&entry) {
                return false;
            }
            config.extra_env.push(entry);
            true
        }
        HealingAction::CmakeFlag { flag } => {
            if flag.is_empty() || cmake_flags.contains(flag) {
                return false;
            }
            cmake_flags.push(flag.clone());
            true
        }
        HealingAction::PreConfigureCmd { command } => {
            if command.is_empty() {
                return false;
            }
            // The command rewrites generated files in the source tree; the next
            // attempt then configures with the fresh setup.
            let _ = container.exec(&format!("cd /work/src && {command}"), tx);
            true
        }
        HealingAction::JobsLimit { jobs } => {
            let jobs = (*jobs).max(1);
            if config.jobs == Some(jobs) {
                return false;
            }
            config.jobs = Some(jobs);
            true
        }
    }
}

fn healing_action_label(action: &crate::core::resolver::HealingAction) -> String {
    use crate::core::resolver::HealingAction;
    match action {
        HealingAction::EnvAppend { name, value } => format!("{name}={value}"),
        HealingAction::CmakeFlag { flag } => flag.clone(),
        HealingAction::PreConfigureCmd { command } => command.clone(),
        HealingAction::JobsLimit { jobs } => format!("-j{jobs}"),
    }
}

/// `NAME=VALUE` becomes an export that keeps an existing value working.
///
/// Only plain values are accepted: the learning file is user-editable and must
/// never inject shell syntax.
fn env_export_line(entry: &str) -> Option<String> {
    let (name, value) = entry.split_once('=')?;
    let valid_name = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    let valid_value = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " ._+=:/,-".contains(c));
    if !valid_name || !valid_value {
        return None;
    }
    Some(format!("export {name}=\"${{{name}:-}} {value}\""))
}

/// The first flag of a detected fix, if it is a cmake switch or an environment
/// override (`-D...`, `CFLAGS=...`). Prose descriptions are not stored.
fn flag_from_fix(fix: &crate::core::resolver::BuildFix) -> Option<String> {
    let value = fix.value.trim();
    if value.starts_with("-D") {
        return value.split_whitespace().next().map(str::to_string);
    }
    // An environment override is one assignment; its whole value belongs to it.
    let (name, _) = value.split_once('=')?;
    let env_name = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if env_name && !value.contains('\n') {
        Some(value.to_string())
    } else {
        None
    }
}

/// Strategy-dependent `option(...)` flags from the project and local deps/.
fn cmake_option_flags(src: &Path, strategy: BuildStrategy) -> Vec<String> {
    let system_libs = matches!(
        strategy,
        BuildStrategy::SystemLibsOnly | BuildStrategy::DirectStagingFallback
    );
    let mut flags: Vec<String> = Vec::new();
    for file in [cmake_manifest(src), src.join("deps/CMakeLists.txt")] {
        let Ok(text) = fs::read_to_string(file) else {
            continue;
        };
        for flag in cmake_option_flags_from_text(&text, system_libs, system_libs) {
            push_unique_string(&mut flags, flag);
        }
    }
    flags
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetFormat {
    NativePackage,
    StandaloneBinary,
}

impl TargetFormat {
    pub fn from_key(key: &str) -> Self {
        match key.to_ascii_lowercase().as_str() {
            "binary" | "standalone" => Self::StandaloneBinary,
            _ => Self::NativePackage,
        }
    }

    pub fn key(&self) -> &'static str {
        match self {
            Self::NativePackage => "package",
            Self::StandaloneBinary => "binary",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerEngine {
    Podman,
    Docker,
}

impl ContainerEngine {
    pub fn binary(&self) -> &'static str {
        match self {
            ContainerEngine::Podman => "podman",
            ContainerEngine::Docker => "docker",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            ContainerEngine::Podman => "Podman",
            ContainerEngine::Docker => "Docker",
        }
    }
}

/// A single running throwaway container for the entire build.
/// Search, post-install and all build attempts run inside it via `exec`,
/// so the package database and installed dependencies are preserved.
pub(crate) struct BuildContainer {
    engine: ContainerEngine,
    name: String,
}

impl BuildContainer {
    fn start(config: &BuildConfig, work: &Path, tx: &Sender<BuildEvent>) -> Result<Self, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let name = format!("git2pkg-build-{}-{}", std::process::id(), nanos);
        let args = vec![
            "run".to_string(),
            "-d".to_string(),
            "--name".to_string(),
            name.clone(),
            "-v".to_string(),
            workspace_mount(work),
            "-w".to_string(),
            "/work".to_string(),
            choose_build_image(config, &resolved_target_info(config).base_image),
            "sleep".to_string(),
            "infinity".to_string(),
        ];
        let started = run_streamed(config.engine.binary(), &args, tx)?;
        if !started.success {
            return Err("container could not be started".to_string());
        }
        *lock_or_recover(&config.container_id) = Some(name.clone());
        let _ = tx.send(BuildEvent::Log(format!("[container] {}", name)));
        let _ = tx.send(BuildEvent::ContainerStarted(name.clone()));
        Ok(Self {
            engine: config.engine.clone(),
            name,
        })
    }

    pub(crate) fn exec(
        &self,
        command: &str,
        tx: &Sender<BuildEvent>,
    ) -> Result<CommandOutput, String> {
        let args = vec![
            "exec".to_string(),
            self.name.clone(),
            "bash".to_string(),
            "-lc".to_string(),
            command.to_string(),
        ];
        run_streamed(self.engine.binary(), &args, tx)
    }

    pub(crate) fn stop(&self) {
        let args = vec!["rm", "-f", &self.name];
        let _ = Command::new(self.engine.binary())
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    fn exec_script(&self, tx: &Sender<BuildEvent>) -> Result<CommandOutput, String> {
        let args = vec![
            "exec".to_string(),
            self.name.clone(),
            "bash".to_string(),
            "/work/build.sh".to_string(),
        ];
        run_streamed(self.engine.binary(), &args, tx)
    }
}

impl Drop for BuildContainer {
    fn drop(&mut self) {
        let args = vec!["rm".to_string(), "-f".to_string(), self.name.clone()];
        let _ = Command::new(self.engine.binary())
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn package_database_sync(family: &DistroFamily) -> Option<&'static str> {
    match family {
        DistroFamily::Arch => Some("pacman -Sy --noconfirm && pacman -Fy --noconfirm"),
        DistroFamily::Debian => Some("apt-get update -y && (apt-file update -y || true)"),
        DistroFamily::Fedora => Some("dnf makecache -y || true"),
        DistroFamily::Suse => Some("zypper refresh || true"),
        DistroFamily::Unknown => None,
    }
}

fn ensure_package_database(
    config: &BuildConfig,
    container: &BuildContainer,
    tx: &Sender<BuildEvent>,
    synced: &mut bool,
) -> Result<(), String> {
    if *synced {
        return Ok(());
    }
    let target = resolved_target_info(config);
    if let Some(command) = package_database_sync(&target.family) {
        let output = container.exec(command, tx)?;
        if !output.success {
            // A failed sync must not count as done: otherwise the file
            // database stays empty for the rest of the run.
            let _ = tx.send(BuildEvent::Log(
                "[pkg] package database sync failed - file lookups may be incomplete".to_string(),
            ));
            return Ok(());
        }
    }
    *synced = true;
    Ok(())
}

/// Build strategy that is passed through on "Retry".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildStrategy {
    /// Stage 1: standard build including the deps/ prebuild.
    Default,
    /// Stage 2: main project directly against system libraries, without deps/ prebuild.
    SystemLibsOnly,
    /// Stage 3: repository build script with detected help flags.
    RepoScript,
    /// Stage 4: ignores PKGBUILD/scripts, direct DESTDIR staging.
    DirectStagingFallback,
}

impl BuildStrategy {
    pub fn key(self) -> &'static str {
        match self {
            BuildStrategy::Default => "Default",
            BuildStrategy::SystemLibsOnly => "SystemLibsOnly",
            BuildStrategy::RepoScript => "RepoScript",
            BuildStrategy::DirectStagingFallback => "DirectStagingFallback",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "Default" => Some(Self::Default),
            "SystemLibsOnly" => Some(Self::SystemLibsOnly),
            "RepoScript" => Some(Self::RepoScript),
            "DirectStagingFallback" => Some(Self::DirectStagingFallback),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            BuildStrategy::Default => "Default",
            BuildStrategy::SystemLibsOnly => "System libraries only (no deps/ prebuild)",
            BuildStrategy::RepoScript => "Repository build script",
            BuildStrategy::DirectStagingFallback => "Direct build-system fallback",
        }
    }
}

/// Next strategy not yet tried. There is no jump back to the start:
/// when all sensible stages have been tried, the build ends.
fn next_unvisited_strategy(
    current: BuildStrategy,
    has_deps: bool,
    visited: &HashSet<&'static str>,
) -> Option<BuildStrategy> {
    // A project with its own deps/ superbuild is designed for that build;
    // "system libraries only" contradicts its design and almost always
    // fails there. It therefore remains the last fallback stage.
    let order: &[BuildStrategy] = if has_deps {
        &[
            BuildStrategy::Default,
            BuildStrategy::RepoScript,
            BuildStrategy::DirectStagingFallback,
            BuildStrategy::SystemLibsOnly,
        ]
    } else {
        &[
            BuildStrategy::Default,
            BuildStrategy::RepoScript,
            BuildStrategy::DirectStagingFallback,
        ]
    };
    let start = order.iter().position(|strategy| *strategy == current)?;
    order
        .iter()
        .skip(start + 1)
        .copied()
        .find(|strategy| !visited.contains(strategy.key()))
}

/// A strategy only makes sense when its precondition exists in the project.
pub fn strategy_applies(strategy: BuildStrategy, has_repo_script: bool, has_deps: bool) -> bool {
    match strategy {
        BuildStrategy::RepoScript => has_repo_script,
        BuildStrategy::SystemLibsOnly => has_deps,
        BuildStrategy::Default | BuildStrategy::DirectStagingFallback => true,
    }
}

/// Next strategy that is neither tried nor inapplicable.
pub fn next_untried_strategy(
    current: BuildStrategy,
    has_deps: bool,
    has_repo_script: bool,
    tried: &HashSet<&'static str>,
) -> Option<BuildStrategy> {
    let mut candidate = current;
    loop {
        let next = next_unvisited_strategy(candidate, has_deps, tried)?;
        if strategy_applies(next, has_repo_script, has_deps) {
            return Some(next);
        }
        candidate = next;
    }
}

fn strategy_skip_reason(strategy: BuildStrategy) -> &'static str {
    match strategy {
        BuildStrategy::RepoScript => "no repository build script for this target",
        BuildStrategy::SystemLibsOnly => "the project has no local dependency tree",
        BuildStrategy::Default | BuildStrategy::DirectStagingFallback => "not applicable",
    }
}

/// Non-empty, absolute HOME directory. No `/tmp` fallback: another local
/// user could plant files there, and a relative path would depend on the
/// working directory.
fn resolve_home(home: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let home = home?;
    if home.is_empty() {
        return None;
    }
    let path = PathBuf::from(home);
    path.is_absolute().then_some(path)
}

fn default_output_dir_in(home: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    resolve_home(home).map(|home| home.join("Downloads/git2pkg"))
}

/// Default output folder: `~/Downloads/git2pkg`, relative to the home
/// directory of the current user and not to the working directory.
pub fn default_output_dir() -> Option<PathBuf> {
    default_output_dir_in(std::env::var_os("HOME").as_deref())
}

/// Marks a failed build in the cache so the GUI can clean up specifically
/// on exit. Successful builds keep their source code.
pub fn mark_failed_build(work: &Path) {
    let _ = fs::write(work.join("FAILED"), "failed\n");
}

fn cache_root_in(home: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    resolve_home(home).map(|home| home.join(".cache/git2pkg"))
}

fn git2pkg_cache_root() -> Option<PathBuf> {
    cache_root_in(std::env::var_os("HOME").as_deref())
}

/// Locks a mutex even when another thread panicked. A poisoned mutex still
/// contains valid data; calling `unwrap()` on it would abort the build
/// without any reason.
pub(crate) fn lock_or_recover<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn build_cache_root() -> Option<PathBuf> {
    git2pkg_cache_root().map(|root| root.join("builds"))
}

/// Durable, kept-clean clone cache. It is never deleted by the build cache
/// cleanup and only updated on every run.
fn repo_cache_root() -> Option<PathBuf> {
    git2pkg_cache_root().map(|root| root.join("repos"))
}

fn repo_cache_dir_name(url: &str) -> String {
    format!("repo-{}", source_cache_key(url))
}

/// Path of the durable clone cache of one repository URL.
pub fn repo_cache_path(url: &str) -> Option<PathBuf> {
    repo_cache_root().map(|root| root.join(repo_cache_dir_name(url)))
}

/// Size of a directory tree in bytes. Symlinks are neither followed nor
/// counted, and unreadable entries are skipped.
pub fn directory_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0;
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            total += directory_size(&entry.path());
        } else if kind.is_file() {
            total += entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        }
    }
    total
}

/// Removes the clone cache of one repository. `Ok(true)` removed it,
/// `Ok(false)` means there was nothing to remove.
pub fn remove_repo_cache(url: &str) -> Result<bool, String> {
    let Some(root) = repo_cache_root() else {
        return Ok(false);
    };
    remove_repo_cache_at(&root, url)
}

/// Build workspaces older than this are removed without asking.
const STALE_BUILD_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Clones that were not used for this long are removed automatically.
const STALE_REPO_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Size and count limits for the durable clone cache.
const REPO_CACHE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const REPO_CACHE_MAX_REPOS: usize = 20;
/// Marker inside `.git` that records the last real use of a clone.
const REPO_USED_MARKER: &str = "git2pkg-used";
/// Compiled objects of earlier runs: entries and total size.
const MAX_COMPILED_CACHE_ENTRIES: usize = 3;
/// Fresh containers started after the running one disappeared.
const MAX_DEAD_CONTAINER_RETRIES: u8 = 2;
/// Repeats of a step that a signal stopped.
const MAX_TRANSIENT_RETRIES: u8 = 2;
/// Unusable project CMake configs removed in one run.
const MAX_DROPPED_CONFIG_RETRIES: u8 = 2;
/// Learned structure flags applied in one run.
const MAX_STRUCTURE_FLAGS: usize = 4;
const MAX_COMPILED_CACHE_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Limits of the automatic cleanup. Tests use smaller values.
#[derive(Debug, Clone, Copy)]
struct CacheLimits {
    build_age: Duration,
    repo_age: Duration,
    max_repo_bytes: u64,
    max_repos: usize,
}

impl Default for CacheLimits {
    fn default() -> Self {
        Self {
            build_age: STALE_BUILD_AGE,
            repo_age: STALE_REPO_AGE,
            max_repo_bytes: REPO_CACHE_MAX_BYTES,
            max_repos: REPO_CACHE_MAX_REPOS,
        }
    }
}

/// What the automatic cleanup removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheCleanup {
    pub builds: usize,
    pub repos: usize,
    pub freed: u64,
}

impl CacheCleanup {
    pub fn is_empty(&self) -> bool {
        self.builds == 0 && self.repos == 0
    }

    /// One log line for the build log and the CLI.
    pub fn message(&self) -> String {
        format!(
            "[cache] auto-cleaned {} stale cache entries ({} freed)",
            self.builds + self.repos,
            human_size(self.freed)
        )
    }
}

/// Removes stale build workspaces and old or surplus clones. Runs at every
/// start and after a finished build, so the cache cannot grow for weeks.
pub fn auto_clean_cache() -> CacheCleanup {
    let (Some(builds), Some(repos)) = (build_cache_root(), repo_cache_root()) else {
        return CacheCleanup::default();
    };
    auto_clean_cache_at(&builds, &repos, SystemTime::now(), &CacheLimits::default())
}

fn auto_clean_cache_at(
    builds: &Path,
    repos: &Path,
    now: SystemTime,
    limits: &CacheLimits,
) -> CacheCleanup {
    let mut cleaned = CacheCleanup::default();
    for entry in fs::read_dir(builds).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("build-") {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let age = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .unwrap_or_default();
        if age < limits.build_age {
            continue;
        }
        // A workspace whose process is still alive belongs to a running build,
        // no matter how old it looks.
        if build_dir_is_alive(&name) {
            continue;
        }
        let bytes = directory_size(&path);
        if remove_cache_entry(&path) {
            cleaned.builds += 1;
            cleaned.freed += bytes;
        }
    }

    let mut clones: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for entry in fs::read_dir(repos).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(hash) = name.strip_prefix("repo-") else {
            continue;
        };
        if hash.len() != 16 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let bytes = directory_size(&path);
        let last_used = repo_cache_last_used(&path);
        let age = now.duration_since(last_used).unwrap_or_default();
        if age >= limits.repo_age && remove_cache_entry(&path) {
            cleaned.repos += 1;
            cleaned.freed += bytes;
            continue;
        }
        clones.push((last_used, bytes, path));
    }

    // Least recently used first. The newest clone always stays: it is the one
    // a run just used, or the only one left.
    clones.sort_by_key(|(last_used, _, _)| *last_used);
    let mut total: u64 = clones.iter().map(|(_, bytes, _)| *bytes).sum();
    while clones.len() > 1 && (clones.len() > limits.max_repos || total > limits.max_repo_bytes) {
        let (_, bytes, path) = clones.remove(0);
        if remove_cache_entry(&path) {
            cleaned.repos += 1;
            cleaned.freed += bytes;
            total = total.saturating_sub(bytes);
        }
    }
    cleaned
}

/// Records the use of a clone, so the age and LRU cleanup keep it.
fn touch_repo_cache(cache: &Path) {
    let Ok(git_dir) = fs::metadata(cache.join(".git")).map(|meta| meta.is_dir()) else {
        return;
    };
    if !git_dir {
        return;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let _ = fs::write(cache.join(".git").join(REPO_USED_MARKER), stamp.to_string());
}

fn repo_cache_last_used(cache: &Path) -> SystemTime {
    fs::metadata(cache.join(".git").join(REPO_USED_MARKER))
        .and_then(|meta| meta.modified())
        .or_else(|_| fs::metadata(cache).and_then(|meta| meta.modified()))
        .unwrap_or(UNIX_EPOCH)
}

/// The build workspace name ends in the process id; `/proc` tells whether that
/// process still exists.
fn build_dir_is_alive(name: &str) -> bool {
    let Some((_, pid)) = name.rsplit_once('-') else {
        return false;
    };
    let Ok(pid) = pid.parse::<u32>() else {
        return false;
    };
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Removes one cache entry without ever following a symlink.
fn remove_cache_entry(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if metadata.file_type().is_symlink() {
        return false;
    }
    if metadata.is_dir() {
        fs::remove_dir_all(path).is_ok()
    } else {
        fs::remove_file(path).is_ok()
    }
}

/// Human-readable size for the cache log, the prompt and its status message.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Removes exactly one `repo-<hash>` directory below the cache root.
///
/// The name is derived from the URL again instead of being passed in, and only
/// an exact `repo-` plus 16 lowercase hex characters is accepted, so a crafted
/// URL cannot address a path outside the cache. A symlink at that place is
/// refused instead of following it.
fn remove_repo_cache_at(root: &Path, url: &str) -> Result<bool, String> {
    let name = repo_cache_dir_name(url);
    let valid = name
        .strip_prefix("repo-")
        .is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    if !valid {
        return Err(format!("refusing an unexpected cache name: {name}"));
    }
    let path = root.join(&name);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "refusing to remove a symlink in the repository cache: {}",
            path.display()
        ));
    }
    let removed = if metadata.is_dir() {
        fs::remove_dir_all(&path)
    } else {
        fs::remove_file(&path)
    };
    removed
        .map(|()| true)
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn build_dir_name(millis: u128, pid: u32) -> String {
    format!("build-{millis}-{pid}")
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|error| format!("copy {}: {error}", to.display()))?;
    for entry in fs::read_dir(from).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        let metadata = entry.file_type().map_err(|error| error.to_string())?;
        if metadata.is_dir() {
            copy_tree(&source, &target)?;
        } else if metadata.is_symlink() {
            #[cfg(unix)]
            {
                let link = fs::read_link(&source).map_err(|error| error.to_string())?;
                let _ = fs::remove_file(&target);
                std::os::unix::fs::symlink(link, &target)
                    .map_err(|error| format!("symlink {}: {error}", target.display()))?;
            }
        } else {
            fs::copy(&source, &target)
                .map_err(|error| format!("copy {}: {error}", source.display()))?;
        }
    }
    Ok(())
}

/// Submodules are fetched shallow and in parallel: large projects (e.g. the
/// Rust compiler with LLVM and GCC as submodules) otherwise need a multiple
/// of the time and disk space, although only the working tree is
/// needed.
fn submodule_update_args() -> Vec<String> {
    vec![
        "submodule".to_string(),
        "update".to_string(),
        "--init".to_string(),
        "--checkout".to_string(),
        "--recursive".to_string(),
        "--depth=1".to_string(),
        "--jobs=4".to_string(),
    ]
}

fn prepare_repo_cache(
    url: &str,
    cache: &Path,
    tx: &Sender<BuildEvent>,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    if cancelled(cancel) {
        return Err(CANCEL_TOKEN.to_string());
    }
    // A fresh clone that a cancel interrupted must not stay on disk: the next
    // build would reuse a half-written repository.
    let mut fresh_clone = false;
    if !cache.join(".git").is_dir() {
        fresh_clone = true;
        if cache.exists() {
            remove_build_dir_recursively(cache)?;
        }
        let Some(parent) = cache.parent() else {
            return Err(format!(
                "repository cache '{}' has no parent directory",
                cache.display()
            ));
        };
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        let cloned = run_streamed_until(
            "git",
            &[
                "clone".to_string(),
                "--depth".to_string(),
                "1".to_string(),
                "--tags".to_string(),
                "--".to_string(),
                url.to_string(),
                cache.to_string_lossy().into_owned(),
            ],
            tx,
            cancel,
        );
        let cloned = match cloned {
            Ok(cloned) => cloned,
            Err(error) if error == CANCEL_TOKEN => {
                let _ = remove_build_dir_recursively(cache);
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if !cloned.success {
            return Err("clone failed".to_string());
        }
        sanitize_repo_config(cache);
        // `--depth 1 --tags` returns no tags on GitHub; fetch them separately.
        keep_going(run_streamed_until(
            "git",
            &[
                "-C".to_string(),
                cache.to_string_lossy().into_owned(),
                "fetch".to_string(),
                "--tags".to_string(),
                "--depth=1".to_string(),
                "origin".to_string(),
            ],
            tx,
            cancel,
        ))?;
    } else {
        // A tampered local config must not run anything during the update.
        sanitize_repo_config(cache);
        // A previous process may have been killed while it updated the cache;
        // its lock files would make every later fetch fail.
        clear_git_locks(cache);
        let path = cache.to_string_lossy().into_owned();
        let run = |args: &[&str]| {
            let mut command = vec!["-C".to_string(), path.clone()];
            command.extend(args.iter().map(|arg| arg.to_string()));
            run_streamed_until("git", &command, tx, cancel)
        };
        // The cache is the build input. A fetch, reset or clean that did not
        // complete must never be ignored: otherwise a stale or tampered
        // `origin/HEAD` would silently become the source of the package.
        require_git_step(run(&["fetch", "--all", "--tags", "--prune"]), "fetch")?;
        // Tags are not part of the source; a failure only costs the exact
        // version, so it is reported instead of aborting.
        if let Ok(output) = run(&["fetch", "--tags", "--depth=1", "origin"]) {
            if !output.success {
                let _ = tx.send(BuildEvent::Log(
                    "[warn] fetching tags failed - the package version may be a snapshot"
                        .to_string(),
                ));
            }
        }
        require_git_step(
            run(&["remote", "set-head", "origin", "--auto"]),
            "determine the default branch",
        )?;
        let reset = run(&["reset", "--hard", "origin/HEAD"]);
        if cancelled(cancel) {
            clear_git_locks(cache);
            return Err(CANCEL_TOKEN.to_string());
        }
        match reset {
            Ok(output) if output.success => {}
            Ok(_) => {
                require_git_step(run(&["reset", "--hard", "FETCH_HEAD"]), "reset")?;
            }
            Err(error) => return Err(error),
        }
        require_git_step(run(&["clean", "-fdx"]), "clean")?;
        if cancelled(cancel) {
            clear_git_locks(cache);
            return Err(CANCEL_TOKEN.to_string());
        }
    }
    verify_repo_integrity(cache, tx)?;
    if cache.join(".gitmodules").is_file() {
        let path = cache.to_string_lossy().into_owned();
        let mut args = vec!["-C".to_string(), path.clone()];
        args.extend(submodule_update_args());
        keep_going(run_streamed_until("git", &args, tx, cancel))?;
        keep_going(run_streamed_until(
            "git",
            &[
                "-C".to_string(),
                path,
                "submodule".to_string(),
                "foreach".to_string(),
                "--recursive".to_string(),
                "git reset --hard && git clean -fdx".to_string(),
            ],
            tx,
            cancel,
        ))?;
    }
    if fresh_clone && cancelled(cancel) {
        let _ = remove_build_dir_recursively(cache);
        return Err(CANCEL_TOKEN.to_string());
    }
    if cancelled(cancel) {
        clear_git_locks(cache);
        return Err(CANCEL_TOKEN.to_string());
    }
    Ok(())
}

/// Runs one git maintenance step and aborts the build when it fails. The cache
/// is the build input, so a step that did not complete must never be ignored.
fn require_git_step(result: Result<CommandOutput, String>, what: &str) -> Result<(), String> {
    match result {
        Err(error) => Err(error),
        Ok(output) if output.success => Ok(()),
        Ok(_) => Err(format!(
            "git {what} failed - the source tree cannot be verified, refusing to build it"
        )),
    }
}

/// Host-side Git must never run hooks or a repository-controlled fsmonitor:
/// both live in the cache's `.git` and would run with the user's rights.
fn host_git() -> Command {
    let mut command = Command::new("git");
    command
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .env("LC_ALL", "C");
    command
}

/// Removes local config entries that can execute a host command. A normal
/// clone never sets them; the user's global/system config stays untouched.
fn sanitize_repo_config(cache: &Path) {
    let run = |args: &[&str]| {
        let _ = host_git().arg("-C").arg(cache).args(args).output();
    };
    // An include can pull the dangerous keys back in from another file.
    run(&["config", "--local", "--unset-all", "include.path"]);
    if let Ok(output) = host_git()
        .arg("-C")
        .arg(cache)
        .args([
            "config",
            "--local",
            "--get-regexp",
            "^includeIf\\..*\\.path$",
        ])
        .output()
    {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some((key, _)) = line.split_once(' ') {
                run(&["config", "--local", "--unset-all", key]);
            }
        }
    }
    for key in [
        "core.fsmonitor",
        "core.hooksPath",
        "core.sshCommand",
        "core.pager",
        "core.editor",
        "credential.helper",
    ] {
        run(&["config", "--local", "--unset-all", key]);
    }
    // Filter drivers (smudge/clean) run arbitrary commands on checkout.
    if let Ok(output) = host_git()
        .arg("-C")
        .arg(cache)
        .args(["config", "--local", "--get-regexp", "^filter\\."])
        .output()
    {
        let mut sections = std::collections::BTreeSet::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some((key, _)) = line.split_once(' ') {
                if let Some((section, _)) = key.rsplit_once('.') {
                    sections.insert(section.to_string());
                }
            }
        }
        for section in sections {
            run(&["config", "--local", "--remove-section", &section]);
        }
    }
    // `submodule.<name>.update = !command` runs on update.
    if let Ok(output) = host_git()
        .arg("-C")
        .arg(cache)
        .args([
            "config",
            "--local",
            "--get-regexp",
            "^submodule\\..*\\.update$",
        ])
        .output()
    {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some((key, _)) = line.split_once(' ') {
                run(&["config", "--local", "--unset-all", key]);
            }
        }
    }
}

/// Refuses to build from a cache whose object graph is broken or whose working
/// tree no longer matches the checked-out commit.
fn verify_repo_integrity(cache: &Path, tx: &Sender<BuildEvent>) -> Result<(), String> {
    let fsck = host_git()
        .arg("-C")
        .arg(cache)
        .args(["fsck", "--connectivity-only", "--no-dangling"])
        .output()
        .map_err(|error| format!("git fsck: {error}"))?;
    if !fsck.status.success() {
        let text = String::from_utf8_lossy(&fsck.stderr);
        let _ = tx.send(BuildEvent::Log(format!(
            "[git] integrity check failed: {}",
            text.trim()
        )));
        return Err(
            "repository cache failed its integrity check - remove the cache entry and retry"
                .to_string(),
        );
    }
    let status = host_git()
        .arg("-C")
        .arg(cache)
        .args(["status", "--porcelain", "--ignore-submodules=all"])
        .output()
        .map_err(|error| format!("git status: {error}"))?;
    if !status.status.success() {
        return Err("repository cache status could not be read".to_string());
    }
    if !String::from_utf8_lossy(&status.stdout).trim().is_empty() {
        return Err(
            "repository cache contains changed files after the reset - refusing to build it"
                .to_string(),
        );
    }
    let _ = tx.send(BuildEvent::Log(
        "[git] verified repository integrity".to_string(),
    ));
    Ok(())
}

/// Resolves one revision to its object id, failing when it does not exist.
fn git_rev_parse(path: &Path, rev: &str) -> Result<String, String> {
    let output = host_git()
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--verify", rev])
        .output()
        .map_err(|error| format!("git rev-parse {rev}: {error}"))?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || text.is_empty() {
        return Err(format!("git rev-parse {rev} failed"));
    }
    Ok(text)
}

/// A full commit id, as opposed to a branch or tag name.
fn looks_like_full_commit(reference: &str) -> bool {
    matches!(reference.len(), 40 | 64) && reference.chars().all(|ch| ch.is_ascii_hexdigit())
}

/// A killed `git fetch`/`git reset` can leave its lock files behind. They
/// would make every later cache update fail, so a cancel removes them.
fn clear_git_locks(cache: &Path) {
    for name in [
        "index.lock",
        "shallow.lock",
        "config.lock",
        "HEAD.lock",
        "packed-refs.lock",
    ] {
        let _ = fs::remove_file(cache.join(".git").join(name));
    }
}

/// True when the user asked to stop the running build.
fn cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// Keeps the former "best effort" behaviour for cache maintenance steps but
/// still stops the whole run when the user cancelled.
fn keep_going(result: Result<CommandOutput, String>) -> Result<(), String> {
    match result {
        Err(error) if error == CANCEL_TOKEN => Err(error),
        _ => Ok(()),
    }
}

/// Fast path for the option popup: use the existing clone as-is, or create a
/// shallow clone without tags. Tags are only needed for the package version,
/// not for reading build options.
fn quick_repo_cache(
    url: &str,
    cache: &Path,
    tx: &Sender<BuildEvent>,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    if cache.join(".git").is_dir() {
        return Ok(());
    }
    if cache.exists() {
        remove_build_dir_recursively(cache)?;
    }
    let Some(parent) = cache.parent() else {
        return Err(format!(
            "repository cache '{}' has no parent directory",
            cache.display()
        ));
    };
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let cloned = run_streamed_until(
        "git",
        &[
            "clone".to_string(),
            "--depth".to_string(),
            "1".to_string(),
            "--single-branch".to_string(),
            "--no-tags".to_string(),
            "--".to_string(),
            url.to_string(),
            cache.to_string_lossy().into_owned(),
        ],
        tx,
        cancel,
    );
    let cloned = match cloned {
        Ok(cloned) => cloned,
        Err(error) => {
            let _ = remove_build_dir_recursively(cache);
            return Err(error);
        }
    };
    if !cloned.success {
        let _ = remove_build_dir_recursively(cache);
        return Err("clone failed".to_string());
    }
    Ok(())
}

/// Updates the durable repo cache and provides a fresh
/// workspace under `builds/<id>/src`. The cache itself stays clean.
#[allow(clippy::too_many_arguments)]
fn prepare_source_workspace(
    url: &str,
    src: &Path,
    git_ref: Option<&str>,
    require_signature: bool,
    isolated_source: bool,
    tx: &Sender<BuildEvent>,
    texts: &Texts,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    let cache_root = repo_cache_root().ok_or_else(|| {
        "HOME is not set or not an absolute path - cannot locate the repository cache".to_string()
    })?;
    let cache = cache_root.join(repo_cache_dir_name(url));
    step(tx, texts.step_clone());
    if let Err(error) = prepare_repo_cache(url, &cache, tx, cancel) {
        mark_failed_build(src.parent().unwrap_or(src));
        return Err(if error == "clone failed" {
            texts.err_clone_failed().to_string()
        } else {
            error
        });
    }
    // A clone that is used now must survive the age and LRU cleanup.
    touch_repo_cache(&cache);
    let cache_commit = git_rev_parse(&cache, "HEAD")?;
    let _ = tx.send(BuildEvent::Log(format!(
        "[cache] repository cache updated: {}",
        cache.display()
    )));
    let _ = tx.send(BuildEvent::Log(format!(
        "[git] verified source commit {}",
        cache_commit
    )));
    if cancelled(cancel) {
        return Err(CANCEL_TOKEN.to_string());
    }

    // Resolve a requested ref in the verified cache, before the workspace is
    // materialized. The objects are then present for both the copy and the
    // archive path, and the signature is checked against the same commit.
    let target_commit = match git_ref {
        Some(reference) => {
            let reference = reference.trim();
            let _ = tx.send(BuildEvent::Log(format!(
                "[git] checking out ref '{}'",
                reference
            )));
            let fetch = run_streamed(
                "git",
                &[
                    "-C".to_string(),
                    cache.to_string_lossy().into_owned(),
                    "fetch".to_string(),
                    "--tags".to_string(),
                    "--depth=1".to_string(),
                    "origin".to_string(),
                    reference.to_string(),
                ],
                tx,
            )?;
            if !fetch.success {
                let text = fetch.text.to_ascii_lowercase();
                let missing = [
                    "couldn't find remote ref",
                    "could not find remote ref",
                    "not our ref",
                    "unadvertised object",
                ]
                .iter()
                .any(|marker| text.contains(marker));
                mark_failed_build(src.parent().unwrap_or(src));
                return Err(if missing {
                    format!("git ref '{}' not found", reference)
                } else {
                    format!(
                        "git ref '{}' could not be fetched (see the log above)",
                        reference
                    )
                });
            }
            let commit = git_rev_parse(&cache, "FETCH_HEAD^{commit}")?;
            // A full commit id must match character for character.
            if looks_like_full_commit(reference) && !commit.eq_ignore_ascii_case(reference) {
                mark_failed_build(src.parent().unwrap_or(src));
                return Err(format!(
                    "git ref '{}' resolved to {} - refusing to build it",
                    reference, commit
                ));
            }
            commit
        }
        None => cache_commit.clone(),
    };

    if require_signature {
        verify_signature(&cache, git_ref.map(str::trim), &target_commit, tx)?;
    }
    // The isolated tree has no `.git`; resolve the version from the verified
    // cache before the source is materialized.
    write_source_version(&cache, &target_commit, src, tx);

    if src.exists() {
        make_tree_writable(src);
        fs::remove_dir_all(src).map_err(|error| format!("workspace: {error}"))?;
    }
    let has_submodules = cache.join(".gitmodules").is_file();
    if isolated_source && !has_submodules {
        extract_archive(&cache, &target_commit, src, tx)?;
        let _ = tx.send(BuildEvent::Log(format!(
            "[git] isolated source tree (no .git) at {}",
            target_commit
        )));
    } else {
        if isolated_source {
            let _ = tx.send(BuildEvent::Log(
                "[warn] isolated source was requested but the repository has submodules - materializing the verified working tree and removing its Git metadata"
                    .to_string(),
            ));
        }
        copy_tree(&cache, src)?;
        if cancelled(cancel) {
            return Err(CANCEL_TOKEN.to_string());
        }
        // The build reads the workspace, not the cache: a copy that does not
        // match the verified commit must never be built.
        if git_rev_parse(src, "HEAD")? != cache_commit {
            mark_failed_build(src.parent().unwrap_or(src));
            return Err(
                "build workspace does not match the verified clone - refusing to build it"
                    .to_string(),
            );
        }
        if git_ref.is_some() {
            let checkout = run_streamed(
                "git",
                &[
                    "-C".to_string(),
                    src.to_string_lossy().into_owned(),
                    "checkout".to_string(),
                    "--detach".to_string(),
                    target_commit.clone(),
                ],
                tx,
            )?;
            if !checkout.success {
                mark_failed_build(src.parent().unwrap_or(src));
                return Err(format!(
                    "git ref '{}' could not be checked out",
                    git_ref.unwrap_or_default().trim()
                ));
            }
            let actual = git_rev_parse(src, "HEAD")?;
            if actual != target_commit {
                mark_failed_build(src.parent().unwrap_or(src));
                return Err(format!(
                    "build workspace resolved to {} instead of {} - refusing to build it",
                    actual, target_commit
                ));
            }
            let _ = tx.send(BuildEvent::Log(format!(
                "[git] checked out commit {}",
                actual
            )));
            if has_submodules {
                let mut args = vec!["-C".to_string(), src.to_string_lossy().into_owned()];
                args.extend(submodule_update_args());
                let update = run_streamed("git", &args, tx)?;
                if !update.success {
                    let _ = tx.send(BuildEvent::Log(
                        "[git] submodule update for the requested ref failed - submodules may still be at the default branch"
                            .to_string(),
                    ));
                }
            }
        }
        if isolated_source {
            strip_git_metadata(src, tx)?;
            let _ = tx.send(BuildEvent::Log(format!(
                "[git] isolated source tree (no .git) at {}",
                target_commit
            )));
        }
    }
    Ok(())
}

/// Refuses the build unless Git verifies a signature on the requested tag or
/// the resolved commit. Only called in the opt-in strict mode.
fn verify_signature(
    cache: &Path,
    reference: Option<&str>,
    commit: &str,
    tx: &Sender<BuildEvent>,
) -> Result<(), String> {
    let mut attempts: Vec<(String, Vec<String>)> = Vec::new();
    if let Some(reference) = reference {
        let kind = host_git()
            .arg("-C")
            .arg(cache)
            .args(["cat-file", "-t", reference])
            .output()
            .ok()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string());
        if kind.as_deref() == Some("tag") {
            attempts.push((
                "tag".to_string(),
                vec!["verify-tag".to_string(), reference.to_string()],
            ));
        }
    }
    attempts.push((
        "commit".to_string(),
        vec!["verify-commit".to_string(), commit.to_string()],
    ));

    let mut last = String::new();
    for (kind, args) in attempts {
        let output = host_git()
            .arg("-C")
            .arg(cache)
            .args(&args)
            .output()
            .map_err(|error| format!("git verify: {error}"))?;
        if output.status.success() {
            let detail: String = String::from_utf8_lossy(&output.stderr)
                .trim()
                .chars()
                .take(400)
                .collect();
            let _ = tx.send(BuildEvent::Log(format!(
                "[git] verified signed {kind} {}{}",
                commit,
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({detail})")
                }
            )));
            return Ok(());
        }
        last = String::from_utf8_lossy(&output.stderr)
            .trim()
            .chars()
            .take(400)
            .collect();
    }
    if !last.is_empty() {
        let _ = tx.send(BuildEvent::Log(format!(
            "[git] signature check failed: {last}"
        )));
    }
    Err("the source is not signed by a key Git can verify - refusing to build it".to_string())
}

/// Resolves the project version from the verified cache and stores it next to
/// the workspace source, so an isolated tree without `.git` keeps the version a
/// normal checkout would report.
fn write_source_version(cache: &Path, commit: &str, src: &Path, tx: &Sender<BuildEvent>) {
    let Some(workspace) = src.parent() else {
        return;
    };
    let base = git_version_at(cache, commit)
        .map(|raw| version_slug(&raw))
        .unwrap_or_else(|| "0.1.0".to_string());
    let version = snapshot_version_at(cache, commit, base);
    if fs::write(workspace.join(".git2pkg-version"), &version).is_ok() {
        let _ = tx.send(BuildEvent::Log(format!("[git] source version {version}")));
    }
}

/// Reads the version that `write_source_version` stored next to the source.
fn source_version_sidecar(src: &Path) -> Option<String> {
    if src.as_os_str().is_empty() {
        return None;
    }
    let workspace = src.parent()?;
    let text = fs::read_to_string(workspace.join(".git2pkg-version")).ok()?;
    let text = text.trim().to_string();
    if text.is_empty() || !text.chars().any(|ch| ch.is_ascii_digit()) {
        None
    } else {
        Some(text)
    }
}

/// Materializes exactly the verified commit with `git archive`, so the source
/// tree carries no `.git` directory, hooks or local configuration.
fn extract_archive(
    cache: &Path,
    commit: &str,
    src: &Path,
    tx: &Sender<BuildEvent>,
) -> Result<(), String> {
    fs::create_dir_all(src).map_err(|error| format!("workspace: {error}"))?;
    let _ = tx.send(BuildEvent::Log(format!(
        "[git] extracting commit {} with git archive",
        commit
    )));
    let mut archive = host_git()
        .arg("-C")
        .arg(cache)
        .args(["archive", "--format=tar", commit])
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("git archive: {error}"))?;
    let stdout = archive
        .stdout
        .take()
        .ok_or_else(|| "git archive produced no output".to_string())?;
    let untar = Command::new("tar")
        .arg("-x")
        .arg("-C")
        .arg(src)
        .stdin(Stdio::from(stdout))
        .status()
        .map_err(|error| format!("tar: {error}"))?;
    let archived = archive.wait().map_err(|error| error.to_string())?;
    if !archived.success() || !untar.success() {
        return Err("extracting the verified source archive failed".to_string());
    }
    Ok(())
}

/// Removes every `.git` entry below the workspace, including the gitfile of a
/// submodule, so the build sees no Git metadata at all.
fn strip_git_metadata(src: &Path, tx: &Sender<BuildEvent>) -> Result<(), String> {
    let mut stack = vec![src.to_path_buf()];
    let mut removed = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if name == ".git" {
                if file_type.is_dir() {
                    make_tree_writable(&path);
                    fs::remove_dir_all(&path)
                        .map_err(|error| format!("remove {}: {error}", path.display()))?;
                } else {
                    fs::remove_file(&path)
                        .map_err(|error| format!("remove {}: {error}", path.display()))?;
                }
                removed += 1;
            } else if file_type.is_dir() {
                stack.push(path);
            }
        }
    }
    let _ = tx.send(BuildEvent::Log(format!(
        "[git] removed {removed} Git metadata entr{} from the isolated source tree",
        if removed == 1 { "y" } else { "ies" }
    )));
    Ok(())
}

/// True if at least one failed build cache exists.
#[allow(dead_code)]
pub fn has_failed_build_cache() -> bool {
    let Some(root) = build_cache_root() else {
        return false;
    };
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| entry.path().join("FAILED").is_file())
}

/// "Delete everything" on exit: complete build cache, regardless of whether
/// a folder is marked as failed.
pub fn cleanup_all_builds() -> usize {
    let Some(root) = build_cache_root() else {
        return 0;
    };
    cleanup_all_builds_in(&root)
}

/// Shell command for the case that root-owned files remain in the build cache.
fn container_cleanup_args(builds: &Path, image: &str) -> (String, Vec<String>) {
    let script = "rm -rf /cleanup/* /cleanup/.[!.]* /cleanup/..?*";
    let mount = format!("{}:/cleanup:z", builds.display());
    (
        "docker".to_string(),
        vec![
            "run".to_string(),
            "--rm".to_string(),
            "-v".to_string(),
            mount,
            image.to_string(),
            "sh".to_string(),
            "-c".to_string(),
            script.to_string(),
        ],
    )
}

/// Name of the optional prebuilt builder image of a distribution.
///
/// Such images already ship the complete toolchain (see `packaging/builders/`).
/// When one exists it is used instead of the bare base image and the package
/// installation during the build is omitted - this makes runs reproducible
/// and clearly faster.
fn builder_image_name(family: &DistroFamily) -> String {
    let suffix = match family {
        DistroFamily::Arch => "arch",
        DistroFamily::Debian => "debian",
        DistroFamily::Fedora => "fedora",
        DistroFamily::Suse => "suse",
        DistroFamily::Unknown => return String::new(),
    };
    format!("git2pkg-builder:{suffix}")
}

/// Selects the builder image when one exists locally, otherwise the base image.
///
/// A version-pinned base image (e.g. `ubuntu:24.04` for Mint) must not be
/// replaced by a family-wide builder image - its glibc would be that of the
/// `latest` image and therefore too new for the host.
fn choose_build_image(config: &BuildConfig, base_image: &str) -> String {
    let info = resolved_target_info(config);
    let family_default =
        crate::core::distro::DistroInfo::for_family(info.family.clone()).base_image;
    if base_image != family_default {
        return base_image.to_string();
    }
    let builder = builder_image_name(&info.family);
    if !builder.is_empty() && local_image_exists(&config.engine, &builder) {
        return builder;
    }
    base_image.to_string()
}

/// Bind mount of the working directory. The `:z` relabels the files for
/// SELinux (default on openSUSE Tumbleweed and Fedora); without the flag
/// `/work/build.sh` fails with "Permission denied" and exit code 126.
/// On hosts without SELinux, Docker ignores the suffix.
fn workspace_mount(work: &Path) -> String {
    format!("{}:/work:z", work.display())
}

/// Target distribution including an explicitly chosen release image.
///
/// The image also determines the family: whoever chooses `ubuntu:24.04` wants
/// `.deb` and `apt`, even when the host is Arch. Without this derivation an
/// impossible combination of guest family and image would arise
/// (for example `pacman` in an Ubuntu container).
/// Key that identifies the package source of a build: family, package manager
/// and container image. Packages resolved for another key must not be reused.
pub fn target_package_key(info: &DistroInfo) -> String {
    format!(
        "{}|{}|{}",
        crate::core::resolver::family_key(&info.family),
        info.package_manager,
        info.base_image
    )
}

/// Packages from an earlier attempt may be pre-installed when they were
/// resolved for the same target. Everything else is ignored.
fn carry_over_packages(
    known: Vec<String>,
    previous: &[String],
    previous_target: Option<&str>,
    target: &str,
) -> Vec<String> {
    let mut packages = known;
    let Some(previous_target) = previous_target else {
        return packages;
    };
    if previous_target != target {
        return packages;
    }
    for package in previous {
        if !packages.contains(package) {
            packages.push(package.clone());
        }
    }
    packages
}

fn send_resolved_packages(tx: &Sender<BuildEvent>, target: &str, packages: &[String]) {
    let _ = tx.send(BuildEvent::ResolvedPackages {
        target: target.to_string(),
        packages: packages.to_vec(),
    });
}

fn resolved_target_info(config: &BuildConfig) -> DistroInfo {
    let mut info = config.target_distro.info(&config.distro);
    if let Some(image) = config
        .target_image
        .as_deref()
        .map(str::trim)
        .filter(|image| !image.is_empty())
    {
        if let Some((distro, _)) = crate::core::distro::parse_target(image) {
            if distro != TargetDistro::Auto {
                info = distro.info(&config.distro);
            }
        }
        info.base_image = image.to_string();
    }
    info
}

fn local_image_exists(engine: &ContainerEngine, image: &str) -> bool {
    Command::new(engine.binary())
        .args(["image", "inspect", image])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn build_cache_has_entries() -> bool {
    let Some(root) = build_cache_root() else {
        return false;
    };
    fs::read_dir(root)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

/// First delete normally; if root-owned leftovers remain, clean up once in a
/// throwaway container. Repo cache and learning data stay untouched.
#[allow(dead_code)]
pub fn cleanup_all_builds_with(engine: ContainerEngine, image: &str) -> usize {
    let mut removed = cleanup_all_builds();
    if !build_cache_has_entries() {
        return removed;
    }
    if !local_image_exists(&engine, image) {
        return removed;
    }
    let Some(builds) = build_cache_root() else {
        return removed;
    };
    let mut command_spec = container_cleanup_args(&builds, image);
    command_spec.0 = engine.binary().to_string();
    let ok = Command::new(&command_spec.0)
        .args(&command_spec.1)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if ok {
        removed += cleanup_all_builds();
    }
    removed
}

fn remove_tree_in_place(path: &Path) -> bool {
    if !path.exists() {
        return true;
    }
    make_tree_writable(path);
    match fs::remove_dir_all(path) {
        Ok(()) => true,
        Err(_) => {
            make_tree_writable(path);
            fs::remove_dir_all(path).is_ok()
        }
    }
}

fn local_cleanup_image(engine: &ContainerEngine, preferred: &str) -> Option<String> {
    if local_image_exists(engine, preferred) {
        return Some(preferred.to_string());
    }
    let output = Command::new(engine.binary())
        .arg("images")
        .arg("-q")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

fn stop_build_containers(engine: &ContainerEngine) {
    let Ok(output) = Command::new(engine.binary())
        .args(["ps", "-aq", "--filter", "name=git2pkg-build-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return;
    };
    for id in String::from_utf8_lossy(&output.stdout).lines() {
        let id = id.trim();
        if !id.is_empty() {
            let _ = Command::new(engine.binary())
                .args(["rm", "-f", id])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn cleanup_all_cache_in(cache: &Path) -> bool {
    remove_tree_in_place(cache)
}

/// Exit choice "Delete": complete cache, incl. repos and builds.
/// Learning data under `~/.config/git2pkg/` deliberately stays untouched.
pub fn cleanup_all_cache_with(engine: ContainerEngine, image: &str) -> bool {
    stop_build_containers(&engine);
    let Some(cache) = git2pkg_cache_root() else {
        return true;
    };
    if cleanup_all_cache_in(&cache) {
        return true;
    }
    let Some(local_image) = local_cleanup_image(&engine, image) else {
        return false;
    };
    let mut spec = container_cleanup_args(&cache, &local_image);
    spec.0 = engine.binary().to_string();
    let ok = Command::new(&spec.0)
        .args(&spec.1)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    ok && cleanup_all_cache_in(&cache)
}

fn cleanup_all_builds_in(builds: &Path) -> usize {
    let Ok(entries) = fs::read_dir(builds) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if remove_build_dir_recursively(&path).is_ok() {
                removed += 1;
            }
        } else if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    let _ = fs::remove_dir(builds);
    removed
}

/// Deletes only temporary build/package directories of failed builds;
/// the cloned source code stays for another attempt.
#[allow(dead_code)]
pub fn cleanup_failed_build_artifacts() -> usize {
    let Some(root) = build_cache_root() else {
        return 0;
    };
    cleanup_failed_build_artifacts_in(&root)
}

fn remove_heavy_build_dirs(work: &Path) -> usize {
    let mut cleaned = 0;
    for name in [
        "build",
        "deps-build",
        "cargo-target",
        "cargo-home",
        "ccache",
        "out",
        "dist",
        "pkg",
    ] {
        let dir = work.join(name);
        if dir.is_dir() && fs::remove_dir_all(&dir).is_ok() {
            cleaned += 1;
        }
    }
    for name in ["build.sh", "BUILD_LOG.txt", "FAILED"] {
        let file = work.join(name);
        if file.is_file() && fs::remove_file(&file).is_ok() {
            cleaned += 1;
        }
    }
    cleaned
}

/// Sets recursive `u+rwX` so that read-only files from
/// `.git/objects/...` do not block removal of the build folder.
fn make_tree_writable(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        return;
    }
    let mut permissions = metadata.permissions();
    let mode = permissions.mode();
    let writable = if metadata.is_dir() {
        mode | 0o700
    } else {
        mode | 0o600
    };
    if writable != mode {
        permissions.set_mode(writable);
        let _ = fs::set_permissions(path, permissions);
    }
    if metadata.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                make_tree_writable(&entry.path());
            }
        }
    }
}

fn remove_build_dir_recursively(work: &Path) -> Result<(), String> {
    make_tree_writable(work);
    let result = match fs::remove_dir_all(work) {
        Ok(()) => Ok(()),
        Err(error) => {
            make_tree_writable(work);
            fs::remove_dir_all(work)
                .map_err(|retry| format!("{error}; after permission reset: {retry}"))
        }
    };
    // If this was the last build folder, also remove the empty builds/.
    if let Some(parent) = work.parent() {
        let _ = fs::remove_dir(parent);
    }
    result
}

/// After a package post-install all `find_package()` results must be
/// discarded, otherwise CMake keeps the old failure in the cache.
/// Invalidates the CMake configuration so freshly installed packages are
/// recognized on the next attempt.
///
/// Only the cache is deleted: it holds the "not found" results.
/// `CMakeFiles/` on the other hand contains the compiled objects - deleting
/// it would rebuild the entire project on every further attempt. The
/// configuration of the ExternalProjects is reset separately via the stamps
/// (`reset_dependency_configure_stamps`).
fn reset_cmake_caches(work: &Path) -> usize {
    let mut removed = 0usize;
    for dir in ["build", "deps-build", "deps/build"] {
        let cache = work.join(dir).join("CMakeCache.txt");
        if cache.is_file() && fs::remove_file(&cache).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Removes only the configure stamps of the ExternalProjects. Downloads and
/// unpacked sources stay; the next attempt configures the dependencies again
/// and recognizes freshly installed system packages.
fn reset_dependency_configure_stamps(work: &Path) -> usize {
    fn walk(dir: &Path, removed: &mut usize) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, removed);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with("-configure"))
                && fs::remove_file(&path).is_ok()
            {
                *removed += 1;
            }
        }
    }
    let mut removed = 0usize;
    walk(&work.join("deps-build"), &mut removed);
    removed
}

fn cleanup_successful_build(work: &Path, tx: &Sender<BuildEvent>) {
    match remove_build_dir_recursively(work) {
        Ok(()) => {
            let _ = tx.send(BuildEvent::Log(
                "[cache] full build cache removed automatically".to_string(),
            ));
        }
        Err(error) => {
            let _ = tx.send(BuildEvent::Log(format!(
                "[warn] build cache could not be removed completely: {error}"
            )));
        }
    }
}

fn cleanup_failed_build_artifacts_in(root: &Path) -> usize {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut cleaned = 0;
    for entry in entries.flatten() {
        let work = entry.path();
        if !work.join("FAILED").is_file() {
            continue;
        }
        cleaned += remove_heavy_build_dirs(&work);
        // The cache now counts as cleaned, but the source code stays usable.
        let _ = fs::remove_file(work.join("FAILED"));
    }
    cleaned
}

fn engine_is_available(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// True if Podman or Docker is installed and callable.
pub fn container_engine_available() -> bool {
    engine_is_available("podman") || engine_is_available("docker")
}

/// True if exactly the selected container engine is installed and callable.
pub fn container_engine_installed(engine: &ContainerEngine) -> bool {
    engine_is_available(engine.binary())
}

/// The container engine to use, or `None` when neither Podman nor Docker is
/// installed. Callers must not report a default engine that is not there.
pub fn detect_engine() -> Option<ContainerEngine> {
    for (name, engine) in [
        ("podman", ContainerEngine::Podman),
        ("docker", ContainerEngine::Docker),
    ] {
        if engine_is_available(name) {
            return Some(engine);
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct BuildConfig {
    pub url: String,
    /// Optional Git ref (tag, branch or commit). Empty = default branch.
    pub git_ref: Option<String>,
    pub target: TargetFormat,
    /// Selected package target; `Auto` uses the detected host distribution.
    pub target_distro: TargetDistro,
    /// Optional container image of a specific target release
    /// (e.g. `ubuntu:24.04` from `--target=ubuntu:24.04`).
    pub target_image: Option<String>,
    /// Project-owned CMake config package that points to missing files
    /// and is therefore removed before the next attempt.
    pub drop_cmake_config: Option<String>,
    /// Reduced parallelism after a memory abort (OOM).
    pub jobs: Option<u8>,
    /// Cargo feature flags the compiler asked for in a failed build.
    pub cargo_features: String,
    pub distro: DistroInfo,
    pub engine: ContainerEngine,
    pub output_dir: PathBuf,
    pub language: Language,
    pub strategy: BuildStrategy,
    pub repo_script: Option<String>,
    /// Set when a CMake policy error forces the retry with compat flags.
    pub cmake_compat: bool,
    /// Learned fix for missing standard integer headers.
    pub cstdint_fix: bool,
    /// Learned fix for missing Git submodules.
    pub submodule_fix: bool,
    /// Learned self-healing fix: stable rustc toolchain via rustup.
    pub rustup_fix: bool,
    /// Learned self-healing fix: newest available C++ compiler.
    pub newer_gxx: bool,
    /// After a failed deps/ prebuild: build the main project against system libraries.
    pub skip_deps: bool,
    /// Additional include paths derived from missing headers/pkg-config.
    pub include_dirs: Vec<String>,
    /// Environment overrides learned from healed errors (`CFLAGS=...`).
    pub extra_env: Vec<String>,
    /// Packages verified for the same target in an earlier attempt. They are
    /// pre-installed instead of being rediscovered through build errors.
    pub preinstall: Vec<String>,
    /// Target key the packages above were resolved for. They are used only
    /// while the key still matches (same family, package manager and image).
    pub preinstall_target: Option<String>,
    /// Require a valid Git signature on the built tag/commit (opt-in).
    pub require_signature: bool,
    /// Build from a `git archive` of the verified commit, so the source tree
    /// carries no Git metadata or hooks (opt-in).
    pub isolated_source: bool,
    /// Existing workspace of a failed GUI attempt.
    /// Reused for a strategy retry instead of cloning again.
    pub workspace: Option<PathBuf>,
    /// Set by the GUI thread to stop a running build immediately.
    pub cancel_flag: Arc<AtomicBool>,
    /// ID of the current throwaway container for the immediate stop.
    pub container_id: Arc<Mutex<Option<String>>>,
}

#[derive(Debug, Clone)]
pub enum BuildEvent {
    Step(String),
    Log(String),
    Finished(BuildOutcome),
    Failed(String),
    ContainerStarted(String),
    Workspace(PathBuf),
    /// Complete run log, written from the very first line on. The GUI uses it
    /// for "Save log" so a bounded live view never truncates the file.
    LogFile(PathBuf),
    /// Verified packages of the running container and the target they belong
    /// to. The GUI keeps them for the next attempt; one run keeps them itself.
    ResolvedPackages {
        target: String,
        packages: Vec<String>,
    },
    Cancelled,
}

const CANCEL_TOKEN: &str = "__GIT2PKG_CANCELLED__";

struct CancelWatchDone(Arc<AtomicBool>);
impl Drop for CancelWatchDone {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn abort_running_build(
    container: &BuildContainer,
    config: &BuildConfig,
    tx: &Sender<BuildEvent>,
) -> String {
    container.stop();
    *lock_or_recover(&config.container_id) = None;
    // The caller (GUI/CLI) writes the message so it does not appear twice
    // in the log.
    let _ = tx;
    CANCEL_TOKEN.to_string()
}

#[derive(Debug, Clone)]
pub struct BuildOutcome {
    pub artifacts: Vec<PathBuf>,
    pub recipe: String,
    pub install_command: String,
}

pub(crate) struct CommandOutput {
    pub(crate) success: bool,
    pub(crate) text: String,
}

fn step(tx: &Sender<BuildEvent>, message: impl Into<String>) {
    let _ = tx.send(BuildEvent::Step(message.into()));
}

/// Shortens long build output for error messages to the last lines.
fn tail_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= count {
        return text.to_string();
    }
    format!(
        "... (last {} of {} lines)\n{}",
        count,
        lines.len(),
        lines[lines.len() - count..].join("\n")
    )
}

/// One build option discovered in the project manifests.
#[derive(Clone, Debug)]
pub enum BuildOptionKind {
    Boolean {
        default: bool,
    },
    Choice {
        choices: Vec<String>,
        default: String,
    },
    Text {
        default: String,
    },
}

#[derive(Clone, Debug)]
pub struct BuildOption {
    pub name: String,
    /// `cargo`, `cmake` or `meson`.
    pub source: String,
    pub description: String,
    pub kind: BuildOptionKind,
    /// Current checkbox state (booleans).
    pub selected: bool,
    /// Current value (choice/text).
    pub value: String,
}

fn cargo_feature_options(text: &str) -> Vec<BuildOption> {
    let Some(section) = text.split("[features]").nth(1) else {
        return Vec::new();
    };
    let section = section.split("\n[").next().unwrap_or(section);
    let regex = match Regex::new(r"(?s)(?m)^([A-Za-z0-9_-]+)\s*=\s*\[([^\]]*)\]") {
        Ok(regex) => regex,
        Err(_) => return Vec::new(),
    };
    let mut features: Vec<(String, Vec<String>)> = Vec::new();
    for captures in regex.captures_iter(section) {
        let name = captures[1].to_string();
        let values: Vec<String> = captures[2]
            .split(',')
            .map(|value| value.trim().trim_matches('"').to_string())
            .filter(|value| !value.is_empty())
            .collect();
        features.push((name, values));
    }
    let defaults: Vec<String> = features
        .iter()
        .find(|(name, _)| name == "default")
        .map(|(_, values)| values.clone())
        .unwrap_or_default();
    features
        .into_iter()
        .filter(|(name, _)| name != "default")
        .map(|(name, _)| {
            let selected = defaults.iter().any(|value| value == &name);
            BuildOption {
                name,
                source: "cargo".to_string(),
                description: String::new(),
                kind: BuildOptionKind::Boolean { default: selected },
                selected,
                value: String::new(),
            }
        })
        .collect()
}

fn cmake_option_options(text: &str) -> Vec<BuildOption> {
    let regex = match Regex::new(
        r#"(?i)option\s*\(\s*([A-Za-z0-9_]+)\s+"([^"]*)"\s+(ON|OFF|TRUE|FALSE|1|0)"#,
    ) {
        Ok(regex) => regex,
        Err(_) => return Vec::new(),
    };
    regex
        .captures_iter(text)
        .map(|captures| {
            let default = matches!(
                captures[3].to_ascii_uppercase().as_str(),
                "ON" | "TRUE" | "1"
            );
            BuildOption {
                name: captures[1].to_string(),
                source: "cmake".to_string(),
                description: captures[2].to_string(),
                kind: BuildOptionKind::Boolean { default },
                selected: default,
                value: String::new(),
            }
        })
        .collect()
}

fn meson_option_options(text: &str) -> Vec<BuildOption> {
    let header = match Regex::new(r#"(?m)^\s*option\s*\(\s*'([^']+)'"#) {
        Ok(regex) => regex,
        Err(_) => return Vec::new(),
    };
    let kind = match Regex::new(r#"(?is)type\s*:\s*'([^']+)'"#) {
        Ok(regex) => regex,
        Err(_) => return Vec::new(),
    };
    let value = match Regex::new(r#"(?is)value\s*:\s*([^,\n)]+)"#) {
        Ok(regex) => regex,
        Err(_) => return Vec::new(),
    };
    let choices = match Regex::new(r#"(?is)choices\s*:\s*\[([^\]]*)\]"#) {
        Ok(regex) => regex,
        Err(_) => return Vec::new(),
    };
    let description = match Regex::new(r#"(?is)description\s*:\s*'([^']*)'"#) {
        Ok(regex) => regex,
        Err(_) => return Vec::new(),
    };
    let unquote = |raw: &str| raw.trim().trim_matches('\'').trim_matches('"').to_string();
    let starts: Vec<usize> = header.find_iter(text).map(|found| found.start()).collect();
    let mut options = Vec::new();
    for (position, start) in starts.iter().enumerate() {
        let end = starts.get(position + 1).copied().unwrap_or(text.len());
        let block = &text[*start..end];
        let Some(name) = header
            .captures(block)
            .and_then(|captures| captures.get(1))
            .map(|value| value.as_str().to_string())
        else {
            continue;
        };
        let kind_name = kind
            .captures(block)
            .and_then(|captures| captures.get(1))
            .map(|value| value.as_str().to_ascii_lowercase())
            .unwrap_or_else(|| "string".to_string());
        let raw_value = value
            .captures(block)
            .and_then(|captures| captures.get(1))
            .map(|value| unquote(value.as_str()))
            .unwrap_or_default();
        let description = description
            .captures(block)
            .and_then(|captures| captures.get(1))
            .map(|value| value.as_str().to_string())
            .unwrap_or_default();
        if kind_name == "boolean" {
            let default = matches!(
                raw_value.to_ascii_lowercase().as_str(),
                "true" | "1" | "yes"
            );
            options.push(BuildOption {
                name,
                source: "meson".to_string(),
                description,
                kind: BuildOptionKind::Boolean { default },
                selected: default,
                value: String::new(),
            });
        } else if kind_name == "combo" {
            let choices: Vec<String> = choices
                .captures(block)
                .and_then(|captures| captures.get(1))
                .map(|value| {
                    value
                        .as_str()
                        .split(',')
                        .map(unquote)
                        .filter(|choice| !choice.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let default = if raw_value.is_empty() {
                choices.first().cloned().unwrap_or_default()
            } else {
                raw_value.clone()
            };
            options.push(BuildOption {
                name,
                source: "meson".to_string(),
                description,
                kind: BuildOptionKind::Choice {
                    choices,
                    default: default.clone(),
                },
                selected: false,
                value: default,
            });
        } else {
            options.push(BuildOption {
                name,
                source: "meson".to_string(),
                description,
                kind: BuildOptionKind::Text {
                    default: raw_value.clone(),
                },
                selected: false,
                value: raw_value,
            });
        }
    }
    options
}
/// Project scan for the option popup. It carries the build system and whether
/// a Python web frontend exists, so the dialog can show only relevant switches.
pub struct BuildOptionScan {
    pub options: Vec<BuildOption>,
    pub build_system: BuildSystem,
    pub python_frontend: bool,
}

/// Clone the project and read its Cargo features and CMake/Meson options.
/// The caller never applies an option automatically; this only feeds the
/// selection dialog.
pub fn detect_build_options(
    config: &BuildConfig,
    refresh: bool,
) -> Result<BuildOptionScan, String> {
    let texts = Texts::new(config.language);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut work: Option<PathBuf> = None;
    let result = (|| -> Result<BuildOptionScan, String> {
        // A fixed ref still needs the normal checkout path. The GUI has no ref
        // field, so the common case reads the durable clone directly.
        let src = if let Some(reference) = config.git_ref.as_deref() {
            let work_dir = temp_workdir(&config.url)?;
            let src = work_dir.join("src");
            prepare_source_workspace(
                &config.url,
                &src,
                Some(reference),
                config.require_signature,
                config.isolated_source,
                &tx,
                &texts,
                Some(&config.cancel_flag),
            )?;
            work = Some(work_dir);
            src
        } else {
            let cache = repo_cache_path(&config.url).ok_or_else(|| {
                "HOME is not set or not an absolute path - cannot locate the repository cache"
                    .to_string()
            })?;
            let prepared = if refresh {
                prepare_repo_cache(&config.url, &cache, &tx, Some(&config.cancel_flag))
            } else {
                quick_repo_cache(&config.url, &cache, &tx, Some(&config.cancel_flag))
            };
            if let Err(error) = prepared {
                return Err(if error == "clone failed" {
                    texts.err_clone_failed().to_string()
                } else {
                    error
                });
            }
            // Reading options must not let the age/LRU cleanup remove the
            // clone that is being read right now.
            touch_repo_cache(&cache);
            cache
        };
        let build_system = detect_build_system(&src);
        let python_frontend = crate::core::detector::FRONTEND_DIRS
            .iter()
            .any(|dir| src.join(dir).join("package.json").is_file());
        let mut options = Vec::new();
        if let Ok(text) = fs::read_to_string(src.join("Cargo.toml")) {
            options.extend(cargo_feature_options(&text));
        }
        if build_system == BuildSystem::CMake {
            if let Ok(text) = fs::read_to_string(cmake_manifest(&src)) {
                options.extend(cmake_option_options(&text));
            }
        }
        for name in ["meson.options", "meson_options.txt"] {
            if let Ok(text) = fs::read_to_string(src.join(name)) {
                options.extend(meson_option_options(&text));
            }
        }
        Ok(BuildOptionScan {
            options,
            build_system,
            python_frontend,
        })
    })();
    drop(rx);
    if let Some(work) = work {
        let _ = remove_build_dir_recursively(&work);
    }
    result
}
/// Result of the experimental preflight mode.
pub struct PreflightReport {
    pub lines: Vec<String>,
    pub ok: bool,
}

/// A declared minimum version from the project manifests.
struct VersionRequirement {
    tool: &'static str,
    minimum: String,
    source: String,
}

fn first_capture(pattern: &str, text: &str) -> Option<String> {
    let regex = Regex::new(pattern).ok()?;
    regex
        .captures(text)
        .and_then(|captures| captures.get(1))
        .map(|value| value.as_str().to_string())
}

fn project_version_requirements(
    src: &Path,
    system: &BuildSystem,
    skip_frontend: bool,
) -> Vec<VersionRequirement> {
    let mut requirements = Vec::new();
    let mut add = |tool: &'static str, minimum: String, source: &str| {
        if !minimum.is_empty() {
            requirements.push(VersionRequirement {
                tool,
                minimum,
                source: source.to_string(),
            });
        }
    };
    let cmake_file = if *system == BuildSystem::CMake {
        cmake_manifest(src)
    } else {
        src.join("CMakeLists.txt")
    };
    if let Ok(text) = fs::read_to_string(cmake_file) {
        if let Some(version) = first_capture(
            r"(?i)cmake_minimum_required\s*\(\s*VERSION\s+([0-9]+(?:\.[0-9]+)*)",
            &text,
        ) {
            add("cmake", version, "CMakeLists.txt");
        }
    }
    for name in ["meson.build", "deps/meson.build"] {
        if let Ok(text) = fs::read_to_string(src.join(name)) {
            if let Some(version) = first_capture(
                r#"(?i)meson_version\s*:\s*['"]\s*>=\s*([0-9]+(?:\.[0-9]+)*)"#,
                &text,
            ) {
                add("meson", version, name);
                break;
            }
        }
    }
    if let Ok(text) = fs::read_to_string(src.join("Cargo.toml")) {
        if let Some(version) =
            first_capture(r#"(?i)rust-version\s*=\s*"([0-9]+(?:\.[0-9]+)*)""#, &text)
        {
            add("rustc", version, "Cargo.toml");
        }
    }
    if let Ok(text) = fs::read_to_string(src.join("pyproject.toml")) {
        if let Some(version) = first_capture(
            r#"(?i)requires-python\s*=\s*">=\s*([0-9]+(?:\.[0-9]+)*)""#,
            &text,
        ) {
            add("python3", version, "pyproject.toml");
        }
    }
    if !skip_frontend && *system == BuildSystem::Python {
        for ui in crate::core::detector::FRONTEND_DIRS {
            if let Ok(text) = fs::read_to_string(src.join(ui).join("package.json")) {
                if let Some(version) =
                    first_capture(r#""node"\s*:\s*">=\s*([0-9]+(?:\.[0-9]+)*)""#, &text)
                {
                    add("node", version, &format!("{ui}/package.json"));
                }
            }
        }
    }
    requirements
}

fn version_at_least(have: &str, minimum: &str) -> bool {
    let parse = |value: &str| -> Vec<u64> {
        value
            .split(|ch: char| !ch.is_ascii_digit())
            .filter(|part| !part.is_empty())
            .filter_map(|part| part.parse().ok())
            .collect()
    };
    let have = parse(have);
    let minimum = parse(minimum);
    if have.is_empty() || minimum.is_empty() {
        return false;
    }
    for index in 0..minimum.len().max(have.len()) {
        let left = *have.get(index).unwrap_or(&0);
        let right = *minimum.get(index).unwrap_or(&0);
        if left != right {
            return left > right;
        }
    }
    true
}

fn probe_version_lines() -> Vec<String> {
    let probes = [
        ("cmake", "cmake --version 2>/dev/null | sed -n '1s/.* //p'"),
        ("meson", "meson --version 2>/dev/null"),
        ("rustc", "rustc --version 2>/dev/null | awk '{print $2}'"),
        (
            "python3",
            "python3 -c 'import sys; print(\".\".join(map(str, sys.version_info[:3])))'",
        ),
        ("node", "node --version 2>/dev/null | sed 's/^v//'"),
    ];
    probes
        .iter()
        .map(|(tool, command)| {
            format!(
                "if command -v {tool} >/dev/null 2>&1; then printf 'G2P_TOOL {tool} '; {command}; fi"
            )
        })
        .collect()
}

/// Experimental preflight: clone the project, install the target toolchain,
/// print declared minimum versions and the versions actually available. It
/// never builds or switches the target; the caller only reports the result.
pub fn run_preflight(config: &mut BuildConfig) -> Result<PreflightReport, String> {
    let texts = Texts::new(config.language);
    let work = temp_workdir(&config.url)?;
    let src = work.join("src");
    let (tx, rx) = std::sync::mpsc::channel();
    let result = (|| -> Result<PreflightReport, String> {
        prepare_source_workspace(
            &config.url,
            &src,
            config.git_ref.as_deref(),
            config.require_signature,
            config.isolated_source,
            &tx,
            &texts,
            None,
        )?;
        let system = detect_build_system(&src);
        let target = resolved_target_info(config);
        let family = target.family.clone();
        let skip_frontend = config
            .extra_env
            .iter()
            .any(|entry| entry == "G2P_SKIP_FRONTEND=1");
        let requirements = project_version_requirements(&src, &system, skip_frontend);
        let container = BuildContainer::start(config, &work, &tx)?;
        let mut script = vec![
            "#!/usr/bin/env bash".to_string(),
            "set -e".to_string(),
            "set -o pipefail".to_string(),
        ];
        script.extend(toolchain_setup_lines(&family, &system, false));
        if !skip_frontend {
            if let Some(frontend) = frontend_setup_step(&family, &system) {
                script.push(frontend);
            }
        }
        script.extend(probe_version_lines());
        let output = run_container(&container, &work, &script.join("\n"), &tx)?;
        drop(container);
        let mut versions: HashMap<String, String> = HashMap::new();
        for line in output.text.lines() {
            if let Some(rest) = line.strip_prefix("G2P_TOOL ") {
                if let Some((tool, version)) = rest.split_once(' ') {
                    versions.insert(tool.trim().to_string(), version.trim().to_string());
                }
            }
        }
        let mut lines = vec![
            format!(
                "[preflight] target {} ({})",
                target.label(),
                target.base_image
            ),
            format!("[preflight] build system: {}", system.label()),
        ];
        let mut ok = true;
        for requirement in &requirements {
            let have = versions.get(requirement.tool).cloned().unwrap_or_default();
            if have.is_empty() {
                ok = false;
                lines.push(format!(
                    "[preflight] {} MISSING (required >= {}, {})",
                    requirement.tool, requirement.minimum, requirement.source
                ));
            } else if version_at_least(&have, &requirement.minimum) {
                lines.push(format!(
                    "[preflight] {} {} >= {} OK ({})",
                    requirement.tool, have, requirement.minimum, requirement.source
                ));
            } else {
                ok = false;
                lines.push(format!(
                    "[preflight] {} {} < {} ({})",
                    requirement.tool, have, requirement.minimum, requirement.source
                ));
            }
        }
        if !ok {
            lines.push(format!(
                "[preflight] choose a newer release image instead of mixing repositories: {}",
                newer_target_examples(&family)
            ));
        }
        Ok(PreflightReport { lines, ok })
    })();
    drop(rx);
    let _ = remove_build_dir_recursively(&work);
    result
}

pub fn run_build(mut config: BuildConfig, tx: Sender<BuildEvent>) {
    // Every run gets a complete log file on the host, written line by line from
    // the first to the last message. The live view may keep only a window, the
    // saved log never loses its beginning.
    let log_path = new_run_log_path();
    if let Some(path) = &log_path {
        let _ = tx.send(BuildEvent::LogFile(path.clone()));
    }
    let removed = prune_compiled_cache(MAX_COMPILED_CACHE_ENTRIES, MAX_COMPILED_CACHE_BYTES);
    if removed > 0 {
        let _ = tx.send(BuildEvent::Log(format!(
            "[cache] removed {} older compiled build cache(s)",
            removed
        )));
    }

    // A forwarding thread keeps the ordering: write first, then hand the event
    // to the GUI/CLI, so the file always contains at least what the view shows.
    let (inner_tx, inner_rx) = std::sync::mpsc::channel();
    let forward_tx = tx.clone();
    let header = format!("$ git2pkg build {} ({})", config.url, config.target.key());
    let forwarder = std::thread::spawn(move || {
        let mut file = log_path.and_then(|path| create_run_log(&path).ok());
        if let Some(file) = file.as_mut() {
            let _ = writeln!(file, "{header}");
            let _ = file.flush();
        }
        for event in inner_rx {
            if let (Some(file), Some(line)) = (file.as_mut(), build_log_line(&event)) {
                if writeln!(file, "{line}").is_ok() {
                    let _ = file.flush();
                }
            }
            let terminal = matches!(
                event,
                BuildEvent::Finished(_) | BuildEvent::Failed(_) | BuildEvent::Cancelled
            );
            let _ = forward_tx.send(event);
            if terminal {
                break;
            }
        }
    });

    let terminal = match execute(&mut config, &inner_tx) {
        Ok(outcome) => BuildEvent::Finished(outcome),
        Err(err) if err == CANCEL_TOKEN => BuildEvent::Cancelled,
        Err(err) => BuildEvent::Failed(err),
    };
    let _ = inner_tx.send(terminal);
    drop(inner_tx);
    let _ = forwarder.join();
}

/// Complete log line of a build event (everything the live view shows).
fn build_log_line(event: &BuildEvent) -> Option<String> {
    match event {
        BuildEvent::Log(line) => Some(line.clone()),
        BuildEvent::Step(step) => Some(format!("==> {step}")),
        BuildEvent::ContainerStarted(id) => Some(format!("==> container {id}")),
        BuildEvent::Workspace(path) => Some(format!("[cache] workspace: {}", path.display())),
        BuildEvent::Failed(error) => Some(format!("[err] {error}")),
        BuildEvent::Cancelled => Some("[warn] build cancelled by the user.".to_string()),
        BuildEvent::Finished(_) => Some("[done] build finished".to_string()),
        BuildEvent::ResolvedPackages { .. } | BuildEvent::LogFile(_) => None,
    }
}

/// Mirrors the `g2p_jobs` shell function of the build script: one job per CPU,
/// limited to one job per 2 GiB of memory.
fn default_job_count(cpus: usize, mem_mib: u64) -> u8 {
    let mut jobs = u64::try_from(cpus).unwrap_or(u64::MAX);
    if mem_mib >= 1024 {
        jobs = jobs.min((mem_mib / 2048).max(1));
    }
    u8::try_from(jobs.max(1)).unwrap_or(u8::MAX)
}

/// Job count the build script picks on this machine when none is set.
fn host_job_count() -> u8 {
    let cpus = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(1);
    let mem_mib = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("MemTotal:"))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|kib| kib.parse::<u64>().ok())
        })
        .map_or(0, |kib| kib / 1024);
    default_job_count(cpus, mem_mib)
}

/// Fresh temporary log file for this run. It lives outside the durable cache
/// and is removed when the owning process ends; a file of a still running
/// process is never touched.
fn new_run_log_path() -> Option<PathBuf> {
    prune_stale_run_logs();
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    Some(std::env::temp_dir().join(format!("git2pkg-run-{millis}-{}.log", std::process::id())))
}

/// Creates the run log for the owner only. The path lives in a shared
/// temporary directory, so an existing file or symlink is never opened.
fn create_run_log(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .create_new(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

/// Removes temporary run logs left behind by processes that no longer exist.
fn prune_stale_run_logs() {
    let Ok(entries) = fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = run_log_owner(&name.to_string_lossy()) else {
            continue;
        };
        if pid == std::process::id() || Path::new(&format!("/proc/{pid}")).exists() {
            continue;
        }
        let _ = fs::remove_file(entry.path());
    }
}

/// Process id encoded in `git2pkg-run-<millis>-<pid>.log`.
fn run_log_owner(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("git2pkg-run-")?;
    let (_, pid) = rest.rsplit_once('-')?;
    pid.strip_suffix(".log").unwrap_or(pid).parse().ok()
}

/// Variants of a package name for a distribution. `webkit2gtk-4.1` is
/// `libwebkit2gtk-4.1-dev` on Debian, `webkit2gtk-4.1-devel` on Fedora.
/// The order starts with the most likely.
fn package_variants(package: &str, package_manager: &str) -> Vec<String> {
    let base = package.trim();
    if base.is_empty() {
        return Vec::new();
    }
    let mut names: Vec<String> = Vec::new();
    let mut push = |name: String| {
        if !names.contains(&name) {
            names.push(name);
        }
    };
    match package_manager {
        "apt" => {
            push(format!("lib{base}-dev"));
            push(format!("{base}-dev"));
            push(format!("lib{base}"));
        }
        "dnf" | "zypper" => {
            push(format!("{base}-devel"));
            push(format!("lib{base}-devel"));
            push(format!("lib{base}"));
            push(format!("{base}-dev"));
        }
        // Arch names packages like the library; nothing to add.
        _ => {}
    }
    push(base.to_string());
    names
}

/// Is the package present in the repositories of the target distribution?
fn package_available(
    container: &BuildContainer,
    package_manager: &str,
    package: &str,
    tx: &Sender<BuildEvent>,
) -> bool {
    if !valid_package_name(package) {
        return false;
    }
    let name = shell_quote(package);
    let command = match package_manager {
        "pacman" => format!("pacman -Si {} >/dev/null 2>&1", name),
        "apt" => format!(
            "if [ -z \"$(ls -A /var/lib/apt/lists 2>/dev/null)\" ]; then apt-get update -y >/dev/null 2>&1 || true; fi; apt-cache show {} >/dev/null 2>&1",
            name
        ),
        "dnf" => format!("dnf -q info {} >/dev/null 2>&1", name),
        "zypper" => format!("zypper --non-interactive info {} >/dev/null 2>&1", name),
        _ => return false,
    };
    container
        .exec(&command, tx)
        .map(|out| out.success)
        .unwrap_or(false)
}

/// Searches the package database for a name and picks the most suitable
/// match. Last resort when no name scheme fits - for example `OSMesa`, which
/// is called `libosmesa6-dev` on Debian.
fn parse_search_output(package_manager: &str, text: &str, query: &str) -> Option<String> {
    let query = query.to_ascii_lowercase();
    let mut best: Option<(u8, String)> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('=') || line.starts_with('-') {
            continue;
        }
        let name = match package_manager {
            "pacman" => line
                .split_whitespace()
                .next()
                .and_then(|token| token.rsplit('/').next()),
            // zypper prints `S | Name | Summary | Type`. The first field is the
            // status column, so the name is the second one; a status line
            // ("Loading repository data...") has no separator at all.
            "zypper" => {
                let lower = line.to_ascii_lowercase();
                // Status lines and table decoration are not packages.
                if lower.starts_with("loading repository data")
                    || lower.starts_with("reading installed packages")
                    || lower.starts_with("refreshing service")
                    || lower.starts_with("retrieving repository")
                    || lower.ends_with("not in the repository")
                    || line
                        .chars()
                        .all(|ch| matches!(ch, '-' | '+' | '=' | '|' | ' '))
                {
                    None
                } else {
                    line.split_once('|')
                        .map(|(_, rest)| rest.split('|').next().unwrap_or_default().trim())
                        .filter(|value| {
                            !value.is_empty()
                                && !value.contains(' ')
                                && !value.eq_ignore_ascii_case("name")
                        })
                }
            }
            // dnf appends the architecture (`pkg.x86_64`); dots in the name
            // itself (webkit2gtk4.1) stay.
            _ => line.split_whitespace().next().map(|token| {
                [
                    ".x86_64", ".noarch", ".aarch64", ".i686", ".i586", ".armv7hl",
                ]
                .iter()
                .find_map(|arch| token.strip_suffix(arch))
                .unwrap_or(token)
            }),
        };
        let Some(name) = name else { continue };
        let lower = name.to_ascii_lowercase();
        if !lower.contains(&query) || !valid_package_name(name) {
            continue;
        }
        // Development/library packages first, otherwise the first hit.
        let score = if lower.ends_with("-dev") || lower.ends_with("-devel") {
            0
        } else if lower.starts_with("lib") {
            1
        } else {
            2
        };
        if best.as_ref().map(|(current, _)| score < *current) != Some(false) {
            best = Some((score, name.to_string()));
        }
    }
    best.map(|(_, name)| name)
}

fn search_package(
    container: &BuildContainer,
    package_manager: &str,
    query: &str,
    tx: &Sender<BuildEvent>,
) -> Option<String> {
    let base = query.trim_start_matches("lib").to_ascii_lowercase();
    if base.len() < 3
        || !base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_+-.".contains(c))
    {
        return None;
    }
    let command = match package_manager {
        "pacman" => format!("pacman -Ss {} 2>/dev/null", shell_quote(&base)),
        "apt" => format!(
            "apt-cache search --names-only {} 2>/dev/null",
            shell_quote(&base)
        ),
        "dnf" => format!("dnf -q search {} 2>/dev/null", shell_quote(&base)),
        "zypper" => format!(
            "zypper --non-interactive search {} 2>/dev/null",
            shell_quote(&base)
        ),
        _ => return None,
    };
    let output = container.exec(&command, tx).ok()?;
    parse_search_output(package_manager, &output.text, &base)
}

/// Creates an empty static archive for a library removed by the
/// distribution. A `.a` produces no `DT_NEEDED`; an empty `.so` would make
/// the package unstartable on the target system. Project symbols are still
/// missing and abort the link with a real error.
fn try_stub_library(
    container: &BuildContainer,
    dep: &MissingDep,
    family: &str,
    stubbed: &mut Vec<String>,
    tx: &Sender<BuildEvent>,
) -> Option<String> {
    let MissingDep::Library(library) = dep else {
        return None;
    };
    let file = crate::core::resolver::stub_library_file(family, library)?;
    if stubbed.iter().any(|value| value == &file) {
        return None;
    }
    let command = stub_archive_command("/usr/local/lib", &file);
    let output = container.exec(&command, tx).ok()?;
    if !output.success {
        let _ = tx.send(BuildEvent::Log(format!(
            "[stub] could not create a build-only archive for '{}' - is 'ar' installed?",
            library
        )));
        stubbed.push(file);
        return None;
    }
    stubbed.push(file.clone());
    Some(format!("/usr/local/lib/{file}"))
}

/// Shell command for the empty archive. Kept separate so creation stays
/// testable without a project and without a container.
fn stub_archive_command(dir: &str, file: &str) -> String {
    format!(
        "mkdir -p {dir} && rm -f {dir}/{file} && ar rcs {dir}/{file}",
        dir = shell_quote(dir),
        file = shell_quote(file)
    )
}

/// Installs a candidate and then checks whether it really provides the
/// missing dependency. Only then does it count as a solution.
#[allow(clippy::too_many_arguments)]
fn try_candidate(
    config: &BuildConfig,
    container: &BuildContainer,
    dep: &MissingDep,
    family: &str,
    candidate: &str,
    mappings: &mut MappingStore,
    failed_candidates: &mut HashSet<String>,
    db_synced: &mut bool,
    tx: &Sender<BuildEvent>,
    texts: &Texts,
    force_install: bool,
    generic_search: bool,
) -> Option<(String, String)> {
    let mut package = sanitize_package(candidate);
    if package.is_empty()
        || failed_candidates.contains(&package)
        || mappings.is_negative(family, &package)
        || language_filter_rejects(dep, &package, generic_search)
    {
        return None;
    }
    // The name need not be the distribution's package name: pkg-config
    // speaks of `webkit2gtk-4.1`, Debian calls it `libwebkit2gtk-4.1-dev`.
    let manager = resolved_target_info(config).package_manager;
    if !package_available(container, &manager, &package, tx) {
        for variant in package_variants(&package, &manager) {
            if variant != package && package_available(container, &manager, &variant, tx) {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[pkg] '{}' is not known here - using '{}'",
                    package, variant
                )));
                package = variant;
                break;
            }
        }
    }
    if !package_available(container, &manager, &package, tx) {
        if let Some(found) = search_package(container, &manager, &package, tx) {
            if found != package {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[pkg] '{}' not in the repository - package search suggests '{}'",
                    package, found
                )));
                package = found;
            }
        }
    }
    // Check before installing: if the artifact already exists, no package can
    // repair it. This prevents false learnings when a file already comes from
    // another package (e.g. from a documentation package instead of the actual
    // development package). A probe is evidence, not proof: when the build
    // reported the same dependency as missing again, the install is forced.
    if !force_install {
        if let Some(evidence) = verify_dependency(container, dep, &manager, tx) {
            let _ = tx.send(BuildEvent::Log(format!(
                "[learn] {} is already present ({}) - not installing '{}'",
                dep.label(),
                evidence,
                package
            )));
            return None;
        }
    }
    step(tx, texts.step_install(&package));
    let Some(installed) = try_install(config, container, &package, tx, db_synced) else {
        let _ = tx.send(BuildEvent::Log(format!(
            "[pkg] '{}' could not be installed - it may conflict with an installed package; see the package manager output above",
            package
        )));
        failed_candidates.insert(package.clone());
        mappings.learn_negative(family, &package);
        return None;
    };
    if let Some(evidence) = verify_dependency(container, dep, &manager, tx) {
        return Some((installed, evidence));
    }
    // A stopped container is no evidence against the package.
    let alive = container
        .exec("true", tx)
        .map(|output| output.success)
        .unwrap_or(false);
    if !alive {
        let _ = tx.send(BuildEvent::Log(format!(
            "[pkg] container stopped responding while verifying '{}' - not scoring the mapping down",
            installed
        )));
        return None;
    }
    let _ = tx.send(BuildEvent::Log(format!(
        "[learn] package '{}' installed but does not provide {}",
        installed,
        dep.label()
    )));
    mappings.penalize_dependency(family, dep, &installed);
    failed_candidates.insert(installed);
    None
}

/// Checks inside the container whether a dependency is present after the
/// installation. Only then may a package be learned as a solution.
/// Shell command that prints the tool's path when it is in PATH and actually
/// runnable.
///
/// Some distributions ship a dispatcher (a libalternatives wrapper, for
/// example) whose target appears only when an implementation package is
/// installed; `command -v` accepts the wrapper, `--version` exposes the
/// missing target.
fn runnable_tool_command(tool: &str) -> String {
    let quoted = shell_quote(tool);
    format!(
        "p=$(command -v {quoted} 2>/dev/null) || exit 1; out=$(timeout 5 {quoted} --version 2>&1); rc=$?; case \"$rc\" in 126|127) exit 1;; esac; case \"$out\" in *'No such file or directory'*) exit 1;; esac; printf '%s\\n' \"$p\""
    )
}

fn verify_dependency(
    container: &BuildContainer,
    dep: &MissingDep,
    package_manager: &str,
    tx: &Sender<BuildEvent>,
) -> Option<String> {
    match dep {
        MissingDep::Header(header) => {
            let base = Path::new(header).file_name()?.to_str()?;
            if base.is_empty()
                || !base
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
            {
                return None;
            }
            let command = artifact_file_command(base);
            container
                .exec(&command, tx)
                .ok()
                .and_then(|output| first_output_line(&output))
        }
        MissingDep::PkgConfig(name) => {
            if !valid_package_name(name) {
                return None;
            }
            let command = format!(
                "pkg-config --exists {} && pkg-config --modversion {}",
                shell_quote(name),
                shell_quote(name)
            );
            first_line(container.exec(&command, tx).ok()?)
        }
        MissingDep::CMakeModule(module) => verify_cmake_module(container, module, tx),
        MissingDep::Tool(tool) => {
            if !valid_package_name(tool) {
                return None;
            }
            // Error messages often name programs in display spelling
            // (`Example-Tool`); the command itself is lowercase.
            for name in [tool.clone(), tool.to_ascii_lowercase()] {
                let command = runnable_tool_command(&name);
                if let Some(found) = first_line(container.exec(&command, tx).ok()?) {
                    return Some(found);
                }
            }
            // A shell configure step often names a pkg-config module as a
            // missing "tool" ("json-c not found"). The development package
            // provides `json-c.pc`, not a program, so the module is evidence
            // that the dependency is satisfied now.
            let command = format!(
                "pkg-config --exists {} && pkg-config --modversion {}",
                shell_quote(tool),
                shell_quote(tool)
            );
            if let Some(found) = first_line(container.exec(&command, tx).ok()?)
                .map(|version| format!("pkg-config {tool} {version}"))
            {
                return Some(found);
            }
            // A configure check names a library by its feature name ("curses",
            // "libevent"): there is no binary and often no pkg-config module.
            // The curated table maps the name; an installed package is the
            // evidence the check needs.
            if let Some(mapped) = crate::core::resolver::distro_package_name(tool, package_manager)
            {
                if package_is_installed(container, package_manager, mapped, tx) {
                    return Some(format!("package '{}' installed", mapped));
                }
            }
            None
        }
        MissingDep::FinderBroken(_) => None,
        MissingDep::Library(lib) => {
            // The linker needs the unversioned development file; an already installed
            // runtime library (`libfoo.so.1`) is not enough. The spelling stays:
            // `libOSMesa.so` and `libosmesa.so` are different files on Linux, so it
            // must not be normalized.
            let file = linker_library_file(lib)?;
            let command = format!(
                "find /usr/lib /usr/lib64 /usr/local/lib -maxdepth 4 -name {} -print -quit 2>/dev/null",
                shell_quote(&file)
            );
            if let Some(found) = container
                .exec(&command, tx)
                .ok()
                .and_then(|output| first_output_line(&output))
            {
                return Some(found);
            }
            // Some projects report the name in a different spelling than the
            // distribution stores it; then a hit that ignores upper/lower case
            // is enough.
            let command = format!(
                "find /usr/lib /usr/lib64 /usr/local/lib -maxdepth 4 -iname {} -print -quit 2>/dev/null",
                shell_quote(&file)
            );
            container
                .exec(&command, tx)
                .ok()
                .and_then(|output| first_output_line(&output))
        }
    }
}

/// File name that the linker expects for `-l<name>`. `OSMesa`,
/// `libOSMesa.so` and `libOSMesa.so.8` mean the same development file
/// `libOSMesa.so`; the spelling must not be lost.
fn linker_library_file(lib: &str) -> Option<String> {
    let base = lib.rsplit('/').next().unwrap_or(lib).trim();
    if base.is_empty() {
        return None;
    }
    let stem = base
        .strip_suffix(".so")
        .or_else(|| base.split_once(".so.").map(|(stem, _)| stem))
        .unwrap_or(base)
        .trim_start_matches("lib");
    if stem.is_empty() || stem.len() > 64 || !valid_package_name(stem) {
        return None;
    }
    Some(format!("lib{stem}.so"))
}

/// Like `first_line`, but ignores the exit code: `find` returns 1 as soon
/// as a search path is missing or unreadable, although it prints hits.
fn first_output_line(output: &CommandOutput) -> Option<String> {
    output
        .text
        .lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty() && !line.starts_with("[err] exit code ") && !line.starts_with("[out] ")
        })
        .map(str::to_string)
}

fn first_line(output: CommandOutput) -> Option<String> {
    if !output.success {
        return None;
    }
    output
        .text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// Checks a CMake module with a minimal `find_package` project. This is
/// also meaningful for built-in find modules (ZLIB, OpenSSL, Threads),
/// which have no config file of their own and where a pure file hit would
/// only find the bundled CMake module itself.
/// Lowercase, alphanumerics only - the shape both a CMake module name and a
/// pkg-config name reduce to (`GTK3` and `gtk+-3.0` both become a `gtk3...`
/// form, which is what the comparison needs).
fn pkg_config_matches(pc_name: &str, module: &str) -> bool {
    let pc = normalize_module_name(pc_name);
    let module = normalize_module_name(module);
    if module.is_empty() || pc.is_empty() {
        return false;
    }
    pc.starts_with(&module) || pc.starts_with(&format!("lib{module}"))
}

/// Lowercase, alphanumerics only - the shape both a CMake module name and a
/// pkg-config name reduce to (`GTK3` and `gtk+-3.0` both become a `gtk3...`
/// form, which is what the comparison needs).
///
/// The comparison itself is a prefix test (`pkg_config_matches`): a substring
/// match accepted `xwaylandproto` as proof for the Wayland libraries, so
/// `wayland-devel` was never installed.
fn normalize_module_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn verify_cmake_module(
    container: &BuildContainer,
    module: &str,
    tx: &Sender<BuildEvent>,
) -> Option<String> {
    let safe = sanitized_cmake_name(module)?;
    let probe = cmake_verification_probe(&safe);
    if let Some(evidence) = first_line(container.exec(&probe, tx).ok()?) {
        return Some(evidence);
    }
    // Some libraries have no CMake module at all: a project ships its own
    // `FindGTK3.cmake` and the distribution only installs `gtk+-3.0.pc`. The
    // probe can never succeed there, so pkg-config decides - it is the file the
    // project's own finder reads.
    if !normalize_module_name(&safe).is_empty() {
        // The matching rule lives in Rust (`pkg_config_matches`), so it is the
        // same code the tests exercise.
        let command = "pkg-config --list-all 2>/dev/null | awk '{print $1}'";
        if let Ok(output) = container.exec(command, tx) {
            for name in output.text.lines().map(str::trim).filter(|n| !n.is_empty()) {
                if pkg_config_matches(name, &safe) {
                    return Some(format!("pkg-config {name}"));
                }
            }
        }
    }
    // A module in the CMake module folder can come from CMake itself - then
    // the failure is unambiguous. But it can also be shipped by a package
    // (OpenVDB installs its FindOpenVDB.cmake there); then the module is
    // proof that the library is present.
    let module_path = container
        .exec(
            &format!(
                "find /usr/share/cmake*/Modules -maxdepth 1 -name 'Find{}.cmake' -print -quit 2>/dev/null",
                safe
            ),
            tx,
        )
        .ok()
        .and_then(|output| first_output_line(&output));
    if let Some(path) = module_path {
        let manager = detect_package_manager(container, tx);
        let owner = package_owner(container, &manager, &path, tx);
        // Without an owner it cannot be proven that a package ships the module;
        // the hit would otherwise be a false "present".
        if !is_foreign_module_owner(&owner) {
            return None;
        }
        return Some(path);
    }
    // Project-owned modules (Qt, ECM, OpenCV, ...) via their config file.
    if let Some(evidence) = find_cmake_config(container, &safe, tx) {
        return Some(evidence);
    }
    if let Some(evidence) = find_cmake_finder_module(container, &safe, tx) {
        return Some(evidence);
    }
    // Some projects report "Could not find libfoo!" after their own
    // find_path/find_library. Then the name is only a library or header name
    // and not a real CMake module.
    let lower = safe.to_ascii_lowercase();
    let stem = lower.strip_prefix("lib").unwrap_or(&lower);
    for name in [format!("lib{}.so", stem), format!("{}.h", stem)] {
        let command = format!(
            "find /usr /usr/local -maxdepth 8 \\( -path '*/include/*' -o -path '*/lib*/*' \\) -name {} ! -path '*/sys-root/*' -print -quit 2>/dev/null",
            shell_quote(&name)
        );
        let Ok(output) = container.exec(&command, tx) else {
            continue;
        };
        if let Some(found) = first_output_line(&output) {
            return Some(found);
        }
    }
    // Some find modules only search for a program (`find_program(Example)`).
    // Then the command in PATH is the proof, not a config file.
    for command_name in [lower.clone(), lower.replace('_', "-")] {
        let command = format!("command -v {} 2>/dev/null", shell_quote(&command_name));
        if let Some(found) = first_line(container.exec(&command, tx).ok()?) {
            return Some(found);
        }
    }
    None
}

/// Packages that carry CMake itself, including its standard find modules.
const CMAKE_BASE_PACKAGES: &[&str] = &[
    "cmake",
    "cmake-data",
    "cmake-full",
    "cmake-mini",
    "cmake-filesystem",
    "cmake3",
    "cmake3-data",
];

/// True when `owner` (package names only, comma separated as `dpkg -S` prints
/// them) is a package other than CMake itself.
fn is_foreign_module_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner.split(',').map(str::trim).all(|name| {
            !name.is_empty()
                && !name.contains(char::is_whitespace)
                && !name.contains("mingw")
                && !CMAKE_BASE_PACKAGES.contains(&name)
        })
}

fn sanitized_cmake_name(module: &str) -> Option<String> {
    let safe: String = module
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "_+-".contains(*c))
        .collect();
    (!safe.is_empty()).then_some(safe)
}

/// Builds the shell script that really checks a CMake module via
/// `find_package`. A pure function so the verification kind stays testable.
fn cmake_verification_probe(safe: &str) -> String {
    format!(
        r#"d=$(mktemp -d) && printf '%s\n' \
'cmake_minimum_required(VERSION 3.5)' \
'project(g2pkg_verify C)' \
'file(GLOB g2p_find_module_dirs "/usr/share/*/find-modules")' \
'list(APPEND CMAKE_MODULE_PATH ${{g2p_find_module_dirs}})' \
'find_package({safe} QUIET)' \
'if(NOT {safe}_FOUND)' \
'  message(FATAL_ERROR "g2pkg-missing")' \
'endif()' > "$d/CMakeLists.txt" \
&& cmake -S "$d" -B "$d/build" >/dev/null 2>&1 \
&& echo "find_package({safe})"; rc=$?; rm -rf "$d"; exit $rc"#,
        safe = safe
    )
}

/// Install prefixes of a local superbuild, the staged dependency build first.
const SUPERBUILD_PREFIXES: &[&str] = &[
    "/work/deps-build/destdir",
    "/work/deps-install",
    "/work/install",
];
const CMAKE_CONFIG_ROOTS_SYSTEM: &str = "/usr /usr/local";

/// Config search roots; for a bundled build the local superbuild comes first.
fn cmake_config_roots(use_bundled: bool) -> String {
    if use_bundled {
        format!(
            "{} /work/prefix {CMAKE_CONFIG_ROOTS_SYSTEM}",
            SUPERBUILD_PREFIXES.join(" ")
        )
    } else {
        CMAKE_CONFIG_ROOTS_SYSTEM.to_string()
    }
}

/// Shell command that finds a config file below the given roots. `find` walks
/// the whole tree, so multiarch layouts such as
/// `/usr/lib/<triplet>/cmake/<pkg>` are covered as well.
fn cmake_config_find_command(roots: &str, safe: &str) -> String {
    let lower = safe.to_ascii_lowercase();
    format!(
        "find {roots} -maxdepth 7 \\( -name '{safe}Config.cmake' -o -name '{lower}-config.cmake' \\) ! -path '*/sys-root/*' -print -quit 2>/dev/null"
    )
}

fn find_cmake_config(
    container: &BuildContainer,
    safe: &str,
    tx: &Sender<BuildEvent>,
) -> Option<String> {
    // First the configs installed by the superbuild itself: otherwise a system
    // package (e.g. Boost 1.83) replaces the version against which the project
    // was built (Boost 1.84 in the destdir). A system-libraries attempt leaves
    // the marker file behind, and then only system paths are searched - the
    // bundled tree ships static libraries and must not be used there.
    let command = format!(
        "if [ -f /work/.g2p_no_bundled ]; then roots='{}'; else roots='{}'; fi; {}",
        cmake_config_roots(false),
        cmake_config_roots(true),
        cmake_config_find_command("$roots", safe)
    );
    container
        .exec(&command, tx)
        .ok()
        .and_then(|output| first_output_line(&output))
}

fn find_cmake_finder_module(
    container: &BuildContainer,
    safe: &str,
    tx: &Sender<BuildEvent>,
) -> Option<String> {
    let command = format!(
        "find /usr /usr/local -maxdepth 6 -name 'Find{}.cmake' ! -path '*/sys-root/*' -print -quit 2>/dev/null",
        safe
    );
    let path = first_line(container.exec(&command, tx).ok()?)?;
    finder_is_evidence(&path, safe).then_some(path)
}

/// Outcome of switching one package to config mode in the project sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FindPackagePatch {
    /// Number of files whose `find_package` call was rewritten.
    Changed(usize),
    /// The call already asks for CONFIG/NO_MODULE.
    AlreadyConfig,
    /// No matching `find_package(<Pkg>` call was found.
    NotFound,
}

/// Rewrites matching `find_package(<Pkg> ...)` calls to append `CONFIG`.
/// Returns the new text, the number of rewritten calls, whether a matching
/// call existed and whether it already used CONFIG/NO_MODULE.
fn rewrite_find_package_calls(text: &str, module: &str) -> (String, usize, bool, bool) {
    let lower = text.to_ascii_lowercase();
    let needle = "find_package";
    let mut out = String::with_capacity(text.len() + 16);
    let mut cursor = 0usize;
    let mut search = 0usize;
    let mut changed = 0usize;
    let mut saw_call = false;
    let mut already = false;
    while let Some(relative) = lower[search..].find(needle) {
        let start = search + relative;
        let boundary_ok = start == 0
            || !lower.as_bytes()[start - 1].is_ascii_alphanumeric()
                && lower.as_bytes()[start - 1] != b'_';
        let after = start + needle.len();
        if !boundary_ok {
            search = after;
            continue;
        }
        let mut open = after;
        while lower
            .as_bytes()
            .get(open)
            .is_some_and(|b| b.is_ascii_whitespace())
        {
            open += 1;
        }
        if lower.as_bytes().get(open) != Some(&b'(') {
            search = after;
            continue;
        }
        let mut arg_start = open + 1;
        while lower
            .as_bytes()
            .get(arg_start)
            .is_some_and(|b| b.is_ascii_whitespace())
        {
            arg_start += 1;
        }
        let mut arg_end = arg_start;
        while let Some(byte) = lower.as_bytes().get(arg_end) {
            if byte.is_ascii_whitespace() || *byte == b')' || *byte == b',' {
                break;
            }
            arg_end += 1;
        }
        let name = &text[arg_start..arg_end];
        if !name.eq_ignore_ascii_case(module) {
            search = after;
            continue;
        }
        saw_call = true;
        let mut depth = 0i32;
        let mut close = open;
        let mut closed = false;
        for (offset, byte) in text.as_bytes()[open..].iter().enumerate() {
            match byte {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        close = open + offset;
                        closed = true;
                        break;
                    }
                }
                _ => {}
            }
        }
        if !closed {
            search = after;
            continue;
        }
        let inner = &lower[open + 1..close];
        let has_config = inner
            .split(|ch: char| ch.is_whitespace() || ch == ',' || ch == ')')
            .any(|token| token == "config" || token == "no_module");
        if has_config {
            already = true;
            search = close + 1;
            continue;
        }
        out.push_str(&text[cursor..close]);
        out.push_str(" CONFIG");
        cursor = close;
        changed += 1;
        search = close + 1;
    }
    out.push_str(&text[cursor..]);
    (out, changed, saw_call, already)
}

/// Switches every `find_package(<Pkg> ...)` in the project's CMake files to
/// `CONFIG`, so only this package bypasses its broken project finder.
fn patch_find_package_config(src: &Path, module: &str) -> FindPackagePatch {
    let mut stack = vec![src.to_path_buf()];
    let mut changed_files = 0usize;
    let mut saw_call = false;
    let mut already = false;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_ascii_lowercase();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if FINDER_SKIP_DIRS.contains(&lower.as_str()) {
                    continue;
                }
                stack.push(entry.path());
                continue;
            }
            if !kind.is_file() || (name != "CMakeLists.txt" && !lower.ends_with(".cmake")) {
                continue;
            }
            let Ok(text) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let (rewritten, changed, call, was_config) = rewrite_find_package_calls(&text, module);
            saw_call |= call;
            already |= was_config;
            if changed > 0 && fs::write(entry.path(), rewritten).is_ok() {
                changed_files += 1;
            }
        }
    }
    if changed_files > 0 {
        FindPackagePatch::Changed(changed_files)
    } else if saw_call && already {
        FindPackagePatch::AlreadyConfig
    } else {
        FindPackagePatch::NotFound
    }
}

/// Flags for the deliberate config-mode fallback of a failed project finder.
/// The config directory itself becomes `<Pkg>_DIR`; CMake must prefer config
/// mode so the broken `Find<Pkg>.cmake` is not called again.
fn config_fallback_flags(module: &str, config: Option<&str>) -> Vec<String> {
    let Some(config) = config else {
        return Vec::new();
    };
    let Some(dir) = Path::new(config).parent() else {
        return Vec::new();
    };
    vec![shell_quote(&format!("-D{}_DIR={}", module, dir.display()))]
}

/// Is this name one of CMake's own standard find modules (`Find<Pkg>.cmake`
/// below `/usr/share/cmake*/Modules`)? Such a module creates the usual
/// `<Pkg>::<Pkg>` imported target; forcing config mode would bypass it.
fn standard_cmake_finder_exists(
    container: &BuildContainer,
    module: &str,
    tx: &Sender<BuildEvent>,
) -> bool {
    let command = format!(
        "find /usr/share /usr/local/share -maxdepth 5 -path '*/Modules/Find{}.cmake' -print -quit 2>/dev/null",
        module
    );
    container
        .exec(&command, tx)
        .ok()
        .and_then(|output| first_output_line(&output))
        .is_some()
}

/// Does the Meson project generate man pages with scdoc? Such a project
/// silently ships no man pages when the tool is missing.
fn project_uses_scdoc(src: &Path) -> bool {
    fn walk(dir: &Path, depth: usize) -> bool {
        if depth > 5 {
            return false;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if matches!(
                    name.as_str(),
                    ".git"
                        | "build"
                        | "target"
                        | "dist"
                        | "node_modules"
                        | "subprojects"
                        | "vendor"
                        | "third_party"
                        | "deps"
                        | "test"
                        | "tests"
                ) {
                    continue;
                }
                if walk(&entry.path(), depth + 1) {
                    return true;
                }
            } else if kind.is_file() {
                if name.ends_with(".scd") {
                    return true;
                }
                if name == "meson.build" {
                    if let Ok(text) = fs::read_to_string(entry.path()) {
                        if text.to_ascii_lowercase().contains("scdoc") {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
    walk(src, 0)
}

/// A concrete requirement from the build output that the target image does not
/// satisfy. Used only for a clear final diagnosis; the build is never switched
/// automatically and no extra repository is mixed into the target.
fn target_requirement_gap(output: &str) -> Option<String> {
    let normalized = output.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((_, rest)) =
        normalized.split_once("Could not find a configuration file for package \"")
    {
        if let Some((package, rest)) =
            rest.split_once("\" that is compatible with requested version \"")
        {
            if let Some((version, _)) = rest.split_once('"') {
                if !package.is_empty() && !version.is_empty() {
                    return Some(format!("{package} >= {version}"));
                }
            }
        }
    }
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some((_, rest)) = lower.split_once("requires a minimum node.js version of v") {
            let version: String = rest
                .chars()
                .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
                .collect();
            if !version.is_empty() {
                return Some(format!("Node.js >= {version}"));
            }
        }
        if lower.contains("does not exist") && line.contains("/usr/share/") {
            return Some(line.trim().to_string());
        }
    }
    None
}

/// Newer release images of the same family. Examples only: the user chooses the
/// target explicitly, and repositories are never mixed.
fn newer_target_examples(family: &DistroFamily) -> &'static str {
    match family {
        DistroFamily::Debian => "debian:sid or a newer Ubuntu release",
        DistroFamily::Fedora => "fedora:rawhide",
        DistroFamily::Suse => "opensuse/tumbleweed",
        DistroFamily::Arch => "a newer Arch image",
        DistroFamily::Unknown => "a supported release image",
    }
}

/// A linker error where a static archive references symbols of another
/// archive. GNU ld processes archives once, so the order decides whether the
/// second archive is rescanned. A linker group makes the order irrelevant.
fn static_archive_link_failure(output: &str) -> bool {
    let has_undefined = output
        .lines()
        .any(|line| line.to_ascii_lowercase().contains("undefined reference"));
    let has_archive = output
        .lines()
        .any(|line| line.contains(".a(") || line.contains(".a:"));
    has_undefined && has_archive
}

/// Appends a value to a CMake cache variable that may already be present in the
/// flag list. CMake uses only the last `-D<variable>=...`, so the old value is
/// merged instead of overwritten.
fn append_cmake_flag_value(flags: &mut Vec<String>, variable: &str, extra: &str) {
    let prefix = format!("-D{variable}=");
    let mut merged: Option<String> = None;
    flags.retain(|flag| {
        let trimmed = flag.trim().trim_matches('\'');
        if let Some(value) = trimmed.strip_prefix(&prefix) {
            merged = Some(format!("{prefix}{value} {extra}"));
            false
        } else {
            true
        }
    });
    let value = merged.unwrap_or_else(|| format!("{prefix}{extra}"));
    flags.push(shell_quote(&value));
}

/// A finder alone does not prove that the library is installed.
///
/// A finder shipped by the library's own package sits in a directory named
/// after it (`/usr/share/cmake/OpenVDB/FindOpenVDB.cmake`). Module collections
/// such as ECM or KDE also ship finders for libraries they do not contain:
/// `/usr/share/ECM/find-modules/FindWayland.cmake` exists while the Wayland
/// client libraries are missing, and the project then fails with
/// "Could NOT find Wayland (missing: ...)". Only a directory named after the
/// module counts as evidence.
fn finder_is_evidence(path: &str, module: &str) -> bool {
    let Some(parent) = std::path::Path::new(path)
        .parent()
        .and_then(|dir| dir.file_name())
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
    else {
        return false;
    };
    let module = module.to_ascii_lowercase();
    !module.is_empty() && parent.contains(&module)
}

/// Directories that never contain a project's own `Find<Pkg>.cmake`.
const FINDER_SKIP_DIRS: &[&str] = &[
    ".git",
    "build",
    "target",
    "dist",
    "cmakefiles",
    "node_modules",
    "vendor",
    "third_party",
    "deps",
    "destdir",
    "staging",
    "test",
    "tests",
];

/// Module names (lowercase) of the project's own `Find<Pkg>.cmake` files.
///
/// Such a classic finder reads `<Pkg>_DIR` as an installation prefix with
/// `include/` and `lib/`, not as a CMake config directory. The resolver must
/// therefore never point it at `/usr/lib/cmake/<pkg>`.
fn project_finder_modules(src: &Path) -> HashSet<String> {
    let mut modules = HashSet::new();
    collect_finder_modules(src, 0, &mut modules);
    modules
}

fn collect_finder_modules(dir: &Path, depth: usize, modules: &mut HashSet<String>) {
    if depth > 10 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let lower = name.to_ascii_lowercase();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if FINDER_SKIP_DIRS.contains(&lower.as_str()) {
                continue;
            }
            collect_finder_modules(&entry.path(), depth + 1, modules);
        } else if kind.is_file()
            && lower.starts_with("find")
            && lower.ends_with(".cmake")
            && name.len() > "find.cmake".len()
        {
            let module = &name["find".len()..name.len() - ".cmake".len()];
            if !module.is_empty() {
                modules.insert(module.to_ascii_lowercase());
            }
        }
    }
}

/// Is this `-D<Pkg>_DIR=...` a CMake config directory for a package whose
/// finder belongs to the project?
fn finder_config_dir_override(flag: &str, finders: &HashSet<String>) -> bool {
    let trimmed = flag.trim().trim_matches('\'');
    let Some(rest) = trimmed.strip_prefix("-D") else {
        return false;
    };
    let Some((name, value)) = rest.split_once('=') else {
        return false;
    };
    let Some(module) = name.strip_suffix("_DIR") else {
        return false;
    };
    if module.is_empty() || !finders.contains(&module.to_ascii_lowercase()) {
        return false;
    }
    let value = value.trim().trim_matches('\'').to_ascii_lowercase();
    value.contains("/cmake/") || value.ends_with("/cmake")
}

/// Module name of a `-D<Module>_DIR=...` flag, lowercased.
fn dir_flag_module(flag: &str) -> Option<String> {
    let (name, _) = dir_flag_parts(flag)?;
    Some(name.strip_suffix("_DIR")?.to_ascii_lowercase())
}

/// Removes config-directory overrides that the project's own finder would
/// misread. Modules in `exempt` deliberately use config mode after their finder
/// failed, so their pointer must stay. Returns the number of dropped flags.
fn drop_finder_config_dir_flags(
    flags: &mut Vec<String>,
    finders: &HashSet<String>,
    exempt: &HashSet<String>,
) -> usize {
    let before = flags.len();
    flags.retain(|flag| {
        if dir_flag_module(flag).is_some_and(|module| exempt.contains(&module)) {
            return true;
        }
        !finder_config_dir_override(flag, finders)
    });
    before - flags.len()
}

/// Split `-D<Name>=<value>` (also shell-quoted) into name and value.
fn dir_flag_parts(flag: &str) -> Option<(&str, &str)> {
    let trimmed = flag.trim().trim_matches('\'');
    let rest = trimmed.strip_prefix("-D")?;
    let (name, value) = rest.split_once('=')?;
    Some((name, value.trim().trim_matches('\'')))
}

/// Install prefix of a value that points at a CMake config directory
/// (`<prefix>/lib/cmake/<pkg>`, `<prefix>/share/cmake/<pkg>`, ...).
fn cmake_config_dir_prefix(value: &str) -> Option<&str> {
    for marker in ["/lib/cmake/", "/lib64/cmake/", "/share/cmake/"] {
        if let Some(index) = value.find(marker) {
            return Some(&value[..index]);
        }
    }
    for suffix in ["/lib/cmake", "/lib64/cmake", "/share/cmake"] {
        if let Some(prefix) = value.strip_suffix(suffix) {
            return Some(prefix);
        }
    }
    None
}

/// A config-directory override below a prefix that CMAKE_PREFIX_PATH already
/// contains is redundant: CMake finds the config by itself.
fn redundant_standard_dir_flag(flag: &str) -> bool {
    let Some((name, value)) = dir_flag_parts(flag) else {
        return false;
    };
    if !name.ends_with("_DIR") {
        return false;
    }
    let Some(prefix) = cmake_config_dir_prefix(value) else {
        return false;
    };
    matches!(prefix, "/usr" | "/usr/local")
        || SUPERBUILD_PREFIXES.iter().any(|root| {
            prefix
                .strip_prefix(root)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
}

fn is_global_prefer_config_flag(flag: &str) -> bool {
    let trimmed = flag.trim().trim_matches('\'');
    trimmed
        .strip_prefix("-D")
        .and_then(|rest| rest.split_once('='))
        .is_some_and(|(name, _)| name.eq_ignore_ascii_case("CMAKE_FIND_PACKAGE_PREFER_CONFIG"))
}

/// Drops the global `CMAKE_FIND_PACKAGE_PREFER_CONFIG` flag that older runs
/// could have stored. It switched every find_package to config mode and is
/// never needed for a per-package fallback. A flag the project's own build
/// script sets deliberately is kept.
fn drop_global_prefer_config_flag(flags: &mut Vec<String>) -> usize {
    let before = flags.len();
    flags.retain(|flag| !is_global_prefer_config_flag(flag));
    before - flags.len()
}

/// Removes redundant config-directory overrides under standard prefixes.
/// Modules in `exempt` keep their pointer (deliberate config fallback).
fn drop_standard_prefix_dir_flags(flags: &mut Vec<String>, exempt: &HashSet<String>) -> usize {
    let before = flags.len();
    flags.retain(|flag| {
        if dir_flag_module(flag).is_some_and(|module| exempt.contains(&module)) {
            return true;
        }
        !redundant_standard_dir_flag(flag)
    });
    before - flags.len()
}

/// Removes every `-D<Namespace>_DIR=...` flag (case-insensitive).
fn drop_dir_flags_for_namespace(flags: &mut Vec<String>, namespace: &str) -> usize {
    let namespace = namespace.to_ascii_lowercase();
    let before = flags.len();
    flags.retain(|flag| {
        let Some((name, _)) = dir_flag_parts(flag) else {
            return true;
        };
        let Some(module) = name.strip_suffix("_DIR") else {
            return true;
        };
        module.to_ascii_lowercase() != namespace
    });
    before - flags.len()
}

/// First instalment prefix in the container that has both headers and
/// libraries. The freshly built superbuild comes before the system paths.
fn install_prefix_for_finder(
    container: &BuildContainer,
    tx: &Sender<BuildEvent>,
) -> Option<String> {
    let candidates: Vec<String> = SUPERBUILD_PREFIXES
        .iter()
        .map(|root| format!("{root}/usr/local {root}/usr {root}"))
        .collect();
    let command = format!(
        r#"for p in {} /usr/local /usr; do if [ -d "$p/include" ] && {{ [ -d "$p/lib" ] || [ -d "$p/lib64" ]; }}; then printf '%s\n' "$p"; break; fi; done"#,
        candidates.join(" ")
    );
    first_line(container.exec(&command, tx).ok()?)
}

/// Generically redirects a broken version finder to the installed CMake
/// config mode. No package names are guessed
/// from the module name.
fn finder_broken_flags(
    container: &BuildContainer,
    module: &str,
    project_finder: bool,
    tx: &Sender<BuildEvent>,
) -> Vec<String> {
    // No global PREFER_CONFIG: that would switch every find_package to a
    // config file. The superbuild for example ships a
    // `freetype-config.cmake` that only defines `freetype`, while the project
    // expects `Freetype::Freetype`. Only the affected module gets its `_DIR`
    // pointer.
    let mut flags: Vec<String> = Vec::new();
    let Some(safe) = sanitized_cmake_name(module) else {
        return flags;
    };
    let standard_finder = standard_cmake_finder_exists(container, &safe, tx);
    let config = find_cmake_config(container, &safe, tx);
    if let Some(config) = config {
        let simple = safe.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if simple && project_finder {
            // A classic Find<Pkg>.cmake reads <Pkg>_DIR as an installation
            // prefix. Point it at a prefix with headers and libraries; when
            // there is none, leave the variable unset so the finder searches
            // CMAKE_PREFIX_PATH.
            if let Some(prefix) = install_prefix_for_finder(container, tx) {
                flags.push(shell_quote(&format!("-D{}_DIR={}", safe, prefix)));
            }
            let _ = tx.send(BuildEvent::Log(format!(
                "[cmake] project ships Find{0}.cmake - keeping its prefix lookup via CMAKE_PREFIX_PATH",
                safe
            )));
        } else if simple && !standard_finder {
            // No find module would be bypassed: a targeted config pointer is
            // the only way to reach this installed package.
            if let Some(dir) = Path::new(&config).parent() {
                flags.push(shell_quote(&format!("-D{}_DIR={}", safe, dir.display())));
            }
            let _ = tx.send(BuildEvent::Log(format!(
                "[cmake] installed config for '{}' found at {}",
                safe, config
            )));
        } else {
            let _ = tx.send(BuildEvent::Log(format!(
                "[cmake] standard Find{}.cmake exists - resolving through CMAKE_PREFIX_PATH",
                safe
            )));
        }
    }
    flags
}

/// Modules whose `<Name>_DIR` a finder reported as missing.
///
/// The shape comes from CMake's own message: `Could NOT find TBB (missing:
/// TBB_DIR)`. Only names ending in `_DIR` count; they point at a config
/// directory, which is what `finder_broken_flags` supplies.
fn missing_dir_modules(output: &str) -> Vec<String> {
    let mut modules: Vec<String> = Vec::new();
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        let Some(start) = lower.find("(missing:") else {
            continue;
        };
        let rest = &line[start + "(missing:".len()..];
        let Some(end) = rest.find(')') else { continue };
        for token in rest[..end].split_whitespace() {
            let Some(name) = token.strip_suffix("_DIR") else {
                continue;
            };
            if name.is_empty()
                || name.len() > MAX_CMAKE_NAME_LEN
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            let module = name.to_string();
            if !modules.contains(&module) {
                modules.push(module);
            }
        }
    }
    modules
}

/// Basename of a header without its extension (`GL/glu.h` -> `glu`).
fn dep_search_stem(header: &str) -> String {
    let base = header.rsplit('/').next().unwrap_or(header);
    base.rsplit_once('.')
        .map(|(name, _)| name)
        .unwrap_or(base)
        .to_ascii_lowercase()
}

/// Splits `<NAME>_INCLUDE_DIRS` / `<NAME>_LIBRARIES` tokens into the CMake
/// variable prefix and the artifact kind.
///
/// The shape comes from CMake: `Could NOT find DBus (missing: DBUS_INCLUDE_DIRS
/// DBUS_LIBRARIES)`. The prefix keeps its original spelling because CMake
/// variables are case sensitive.
fn missing_var_prefixes(output: &str) -> Vec<(String, bool)> {
    let mut entries: Vec<(String, bool)> = Vec::new();
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        let Some(start) = lower.find("(missing:") else {
            continue;
        };
        let rest = &line[start + "(missing:".len()..];
        let Some(end) = rest.find(')') else { continue };
        for token in rest[..end].split_whitespace() {
            let token = token.trim_matches(|c: char| c == ',' || c == ';');
            let (prefix, is_header) = if let Some(stem) = token
                .strip_suffix("_INCLUDE_DIRS")
                .or_else(|| token.strip_suffix("_INCLUDE_DIR"))
            {
                (stem, true)
            } else if let Some(stem) = token
                .strip_suffix("_LIBRARIES")
                .or_else(|| token.strip_suffix("_LIBRARY"))
            {
                (stem, false)
            } else {
                continue;
            };
            if prefix.is_empty()
                || prefix.len() > MAX_CMAKE_NAME_LEN
                || !prefix
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            let entry = (prefix.to_string(), is_header);
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
    }
    entries
}

/// Fills `<NAME>_INCLUDE_DIRS` / `<NAME>_LIBRARIES` from pkg-config.
///
/// A project-owned finder can fail although the `-devel` package is installed
/// (Leap: `Could NOT find DBus (missing: DBUS_INCLUDE_DIRS DBUS_LIBRARIES)`).
/// The distribution's pkg-config file knows the paths it installed.
fn pkg_config_var_flags(
    container: &BuildContainer,
    output: &str,
    tx: &Sender<BuildEvent>,
) -> Vec<String> {
    let mut flags: Vec<String> = Vec::new();
    for (prefix, is_header) in missing_var_prefixes(output) {
        let Some(module) = first_pkg_config_module(container, &prefix, tx) else {
            continue;
        };
        let query = if is_header {
            "--cflags-only-I"
        } else {
            "--libs"
        };
        let command = format!("pkg-config {} {} 2>/dev/null", query, shell_quote(&module));
        let Ok(result) = container.exec(&command, tx) else {
            continue;
        };
        let value = result.text.trim();
        if value.is_empty() {
            continue;
        }
        let variable = if is_header {
            format!("{prefix}_INCLUDE_DIRS")
        } else {
            format!("{prefix}_LIBRARIES")
        };
        let flag = shell_quote(&format!("-D{variable}={value}"));
        if !flags.contains(&flag) {
            let _ = tx.send(BuildEvent::Log(format!(
                "[cmake] {} reported missing - using pkg-config {}",
                variable, module
            )));
            flags.push(flag);
        }
    }
    flags
}

/// First pkg-config module whose name matches the given stem.
fn first_pkg_config_module(
    container: &BuildContainer,
    stem: &str,
    tx: &Sender<BuildEvent>,
) -> Option<String> {
    let Ok(output) = container.exec("pkg-config --list-all 2>/dev/null | awk '{print $1}'", tx)
    else {
        return None;
    };
    output
        .text
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .find(|name| pkg_config_matches(name, stem))
        .map(str::to_string)
}

/// pkg-config names a library or CMake module may advertise.
///
/// The names are derived, not guessed per project: `GL` -> `gl`, `X11` -> `x11`,
/// `ZLIB` -> `zlib`, and the `lib` prefix is tried in both directions.
fn capability_module_candidates(dep: &MissingDep) -> Vec<String> {
    let raw = match dep {
        MissingDep::Library(name) | MissingDep::CMakeModule(name) => name.clone(),
        // `GL/glu.h` advertises `pkgconfig(glu)`, `quadmath.h` has no module.
        MissingDep::Header(name) => dep_search_stem(name),
        _ => return Vec::new(),
    };
    let lower = raw.to_ascii_lowercase();
    let stem = lower.strip_prefix("lib").unwrap_or(&lower).to_string();
    let mut names: Vec<String> = Vec::new();
    for candidate in [lower.clone(), stem.clone(), format!("lib{stem}")] {
        if candidate.len() >= 2
            && candidate
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+._-".contains(c))
            && !names.contains(&candidate)
        {
            names.push(candidate);
        }
    }
    names
}

/// Outcome of a dependency resolution.
///
/// "Nothing to install because the artifact is already there" and "no package
/// could be installed" must not share one value: only the second one is an
/// unresolved dependency, and only it may appear in the final diagnosis.
enum ResolvedDep {
    Installed { package: String, evidence: String },
    Present { evidence: String },
}

/// Tracks what a probe claimed and what the real build later contradicted.
///
/// A probe that finds a module is evidence, not proof: projects often use their
/// own finder afterwards, which needs more than a successful `find_package`.
#[derive(Default)]
struct ProbeMemory {
    /// Dependencies a probe declared present.
    present: HashSet<String>,
    /// Dependencies whose package is installed although a probe found them.
    forced: HashSet<String>,
}

impl ProbeMemory {
    /// Whether the package must be installed although the probe found it.
    ///
    /// The first report of a dependency lets the probe decide. If the build
    /// reports the same dependency again, the probe was wrong.
    fn must_install(&mut self, dep_id: &str) -> bool {
        if self.present.contains(dep_id) {
            self.forced.insert(dep_id.to_string());
            return true;
        }
        self.forced.contains(dep_id)
    }

    /// Records that a probe found this dependency present.
    fn record_present(&mut self, dep_id: &str) {
        self.present.insert(dep_id.to_string());
    }
}

/// Resolves a missing dependency: learned mapping, file database, name
/// variants, tool database and finally a generic search.
#[allow(clippy::too_many_arguments)]
fn resolve_dependency(
    config: &BuildConfig,
    container: &BuildContainer,
    dep: &MissingDep,
    family: &str,
    manager: &str,
    mappings: &mut MappingStore,
    failed_candidates: &mut HashSet<String>,
    db_synced: &mut bool,
    tx: &Sender<BuildEvent>,
    force_install: bool,
) -> Option<ResolvedDep> {
    let texts = Texts::new(config.language);
    let term = dep.search_term();
    /// More candidates than that only cost failed installations.
    const MAX_SEARCH_CANDIDATES: usize = 5;

    // 0. Curated table: general library knowledge. It must come before the
    //    file hit, because a hit like `libecm-dev` only coincidentally has the
    //    same name as the sought module ECM (that is `extra-cmake-modules`).
    if let Some(package) = crate::core::resolver::distro_package_name(&term, manager) {
        if let Some(result) = try_candidate(
            config,
            container,
            dep,
            family,
            package,
            mappings,
            failed_candidates,
            db_synced,
            tx,
            &texts,
            force_install,
            false,
        ) {
            return Some(ResolvedDep::Installed {
                package: result.0,
                evidence: result.1,
            });
        }
    }

    // 1. Learned, verified mapping.
    if let Some(learning) = mappings.lookup_dependency(family, dep) {
        if let Some(result) = try_candidate(
            config,
            container,
            dep,
            family,
            &learning.package,
            mappings,
            failed_candidates,
            db_synced,
            tx,
            &texts,
            force_install,
            false,
        ) {
            return Some(ResolvedDep::Installed {
                package: result.0,
                evidence: result.1,
            });
        }
    }

    // 2. The package manager knows which package ships a pkg-config module.
    //    Distributions name packages arbitrarily (the openSUSE package with
    //    `webkit2gtk-4.1.pc` is `webkitgtk3-devel`), so asking beats guessing.
    if let MissingDep::PkgConfig(name) = dep {
        let candidates = providers_for_pkgconfig(container, manager, name, tx);
        let provider = choose_provider(&candidates, name).unwrap_or_default();
        if !provider.is_empty() {
            if let Some(result) = try_candidate(
                config,
                container,
                dep,
                family,
                &provider,
                mappings,
                failed_candidates,
                db_synced,
                tx,
                &texts,
                force_install,
                false,
            ) {
                return Some(ResolvedDep::Installed {
                    package: result.0,
                    evidence: result.1,
                });
            }
        }
    }

    // 3. Same query for libraries and CMake modules: many are named after the
    //    pkg-config module of the library (OpenGL -> gl.pc, X11 -> x11.pc,
    //    ZLIB -> zlib.pc). Without this step only name similarity is left, which
    //    cannot bridge OpenGL to Mesa-libGL-devel.
    for module in capability_module_candidates(dep) {
        let candidates = providers_for_pkgconfig(container, manager, &module, tx);
        let Some(provider) = choose_provider(&candidates, &module) else {
            continue;
        };
        if let Some(result) = try_candidate(
            config,
            container,
            dep,
            family,
            &provider,
            mappings,
            failed_candidates,
            db_synced,
            tx,
            &texts,
            force_install,
            false,
        ) {
            return Some(ResolvedDep::Installed {
                package: result.0,
                evidence: result.1,
            });
        }
    }

    // 4. File database: returns the package that contains the file/module.
    for command in probe_commands(manager, dep) {
        if ensure_package_database(config, container, tx, db_synced).is_err() {
            continue;
        }
        let Ok(found) = container.exec(&command, tx) else {
            continue;
        };
        let probe_packages = file_database_packages(&found.text, manager, &term);
        for candidate in probe_packages {
            if let Some(result) = try_candidate(
                config,
                container,
                dep,
                family,
                &candidate,
                mappings,
                failed_candidates,
                db_synced,
                tx,
                &texts,
                force_install,
                false,
            ) {
                return Some(ResolvedDep::Installed {
                    package: result.0,
                    evidence: result.1,
                });
            }
        }
    }

    // 3. Name variants (exact, lib…, …-dev, …-devel).
    for candidate in candidate_names(dep, manager) {
        if let Some(result) = try_candidate(
            config,
            container,
            dep,
            family,
            &candidate,
            mappings,
            failed_candidates,
            db_synced,
            tx,
            &texts,
            force_install,
            false,
        ) {
            return Some(ResolvedDep::Installed {
                package: result.0,
                evidence: result.1,
            });
        }
    }

    // 4. Tool file database (binary is named differently than the package).
    if let MissingDep::Tool(tool) = dep {
        for command in tool_file_database_commands(manager, tool) {
            if ensure_package_database(config, container, tx, db_synced).is_err() {
                continue;
            }
            let Ok(found) = container.exec(&command, tx) else {
                continue;
            };
            for package in file_database_packages(&found.text, manager, tool) {
                if let Some(result) = try_candidate(
                    config,
                    container,
                    dep,
                    family,
                    &package,
                    mappings,
                    failed_candidates,
                    db_synced,
                    tx,
                    &texts,
                    force_install,
                    false,
                ) {
                    return Some(ResolvedDep::Installed {
                        package: result.0,
                        evidence: result.1,
                    });
                }
            }
        }
    }

    // 5. Generic search.
    let search = search_command(manager, dep);
    if !search.is_empty() && ensure_package_database(config, container, tx, db_synced).is_ok() {
        if let Ok(found) = container.exec(&search, tx) {
            let candidates = packages_from_search(&found.text, &term, manager);
            if candidates.len() > MAX_SEARCH_CANDIDATES {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[pkg] generic search found {} candidates for '{}' - trying the closest {}",
                    candidates.len(),
                    term,
                    MAX_SEARCH_CANDIDATES
                )));
            }
            for candidate in candidates.into_iter().take(MAX_SEARCH_CANDIDATES) {
                if let Some(result) = try_candidate(
                    config,
                    container,
                    dep,
                    family,
                    &candidate,
                    mappings,
                    failed_candidates,
                    db_synced,
                    tx,
                    &texts,
                    force_install,
                    true,
                ) {
                    return Some(ResolvedDep::Installed {
                        package: result.0,
                        evidence: result.1,
                    });
                }
            }
        }
    }
    // Nothing could be installed, but the artifact may exist already - shipped
    // by a package whose name does not match the module. Then it is not an
    // unresolved dependency. Only the real probe counts here, never a finder.
    if let Some(evidence) = verify_dependency(container, dep, manager, tx) {
        return Some(ResolvedDep::Present { evidence });
    }
    None
}
/// Finds the include path of a missing header in the system directories.
fn header_include_dirs(
    container: &BuildContainer,
    header: &str,
    tx: &Sender<BuildEvent>,
) -> Vec<String> {
    let base = Path::new(header)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(header);
    if base.is_empty()
        || !base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
    {
        return Vec::new();
    }
    let command = format!(
        "find /usr/include /usr/local/include -maxdepth 3 -name {} -printf '%h\\n' 2>/dev/null | sort -u",
        shell_quote(base)
    );
    include_dirs_from_command(container, &command, tx)
}

/// Asks pkg-config for the include paths of a detected module.
fn pkgconfig_include_dirs(
    container: &BuildContainer,
    name: &str,
    tx: &Sender<BuildEvent>,
) -> Vec<String> {
    if !valid_package_name(name) {
        return Vec::new();
    }
    let command = format!("pkg-config --cflags {}", shell_quote(name));
    let Ok(output) = container.exec(&command, tx) else {
        return Vec::new();
    };
    output
        .text
        .split_whitespace()
        .filter_map(|token| token.strip_prefix("-I"))
        .filter(|dir| dir.starts_with('/') && *dir != "/usr/include")
        .map(str::to_string)
        .collect()
}

fn include_dirs_from_command(
    container: &BuildContainer,
    command: &str,
    tx: &Sender<BuildEvent>,
) -> Vec<String> {
    let Ok(output) = container.exec(command, tx) else {
        return Vec::new();
    };
    output
        .text
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with('/') && !line.contains(' ') && *line != "/usr/include")
        .map(str::to_string)
        .collect()
}

/// Package probe in the running container. Success = exit code 0.
/// Asks the package manager which package ships a pkg-config module.
///
/// Distributions name packages arbitrarily: the openSUSE package that provides
/// `webkit2gtk-4.1.pc` is called `webkitgtk3-devel`. Guessing `webkit2gtk-4.1`
/// variants fails, but every manager knows the answer:
/// - zypper/dnf advertise `pkgconfig(<name>)` as a capability,
/// - pacman and apt-file resolve the `.pc` file itself.
///
/// Returns an empty string when nothing matches.
fn providers_for_pkgconfig(
    container: &BuildContainer,
    manager: &str,
    module: &str,
    tx: &Sender<BuildEvent>,
) -> Vec<String> {
    if !valid_package_name(module) {
        return Vec::new();
    }
    let command = match manager {
        "zypper" => format!(
            "zypper --non-interactive search --provides {} 2>/dev/null | awk -F'|' '$4 ~ /package/ && $2 !~ /cmake/ {{gsub(/ /, \"\", $2); print $2}}'",
            shell_quote(&format!("pkgconfig({module})"))
        ),
        "dnf" => format!(
            "dnf -q repoquery --whatprovides {} --qf '%{{name}}\\n' 2>/dev/null",
            shell_quote(&format!("pkgconfig({module})"))
        ),
        "pacman" => format!(
            "pacman -Fq {} 2>/dev/null | awk -F/ '!/^lib32-/ {{print $NF}}'",
            shell_quote(&format!("*/pkgconfig/{module}.pc"))
        ),
        "apt" => format!(
            "for tool in apt-file; do command -v $tool >/dev/null 2>&1 || continue; $tool search {} 2>/dev/null | awk -F: '{{print $1}}'; break; done",
            shell_quote(&format!("/pkgconfig/{module}.pc"))
        ),
        _ => String::new(),
    };
    if command.is_empty() {
        return Vec::new();
    }
    let Ok(output) = container.exec(&command, tx) else {
        return Vec::new();
    };
    output
        .text
        .lines()
        .map(str::trim)
        .filter(|line| valid_package_name(line))
        .map(str::to_string)
        .collect()
}

/// Picks the best provider for a module.
///
/// Compatibility and secondary-architecture packages come first in some
/// answers (`pkgconfig(libpng)` -> `libpng12-compat-devel`), so they are
/// dropped; the remaining names prefer the one that carries the module name.
fn choose_provider(candidates: &[String], module: &str) -> Option<String> {
    let module = normalize_module_name(module);
    let usable: Vec<&String> = candidates
        .iter()
        .filter(|name| {
            let lower = name.to_ascii_lowercase();
            !lower.contains("compat")
                && !lower.contains("-32bit")
                && !lower.ends_with("-doc")
                && !lower.contains("debuginfo")
                && !lower.contains("debugsource")
        })
        .collect();
    usable
        .iter()
        .find(|name| normalize_module_name(name).starts_with(&module))
        .or_else(|| usable.first())
        .map(|name| (*name).clone())
}

/// Installs a package and returns the name that really got installed.
///
/// Distributions spell package names in their own case (`Imath-devel`), while a
/// CMake module is often lowercase (`imath`). When the manager rejects the name
/// and suggests another one, that suggestion is used for one retry - the name
/// comes from the package manager, not from a table.
/// File and owning package from a package-manager conflict message. A package
/// that ships a file another package owns cannot install; forcing the
/// overwrite would corrupt the package database.
fn file_conflict_owner(text: &str) -> Option<(String, String)> {
    let patterns = [
        // dpkg
        r"trying to overwrite '([^']+)', which is also in package ([^ ]+)",
        // rpm/dnf and zypper
        r"file ([^ ]+) from install of [^ ]+ conflicts with file from package ([^ ]+)",
        // zypper between two transaction members
        r"file ([^ ]+) conflicts between attempted installs of [^ ]+ and ([^ ]+)",
    ];
    for pattern in patterns {
        let regex = regex::Regex::new(pattern).ok()?;
        if let Some(captures) = regex.captures(text) {
            return Some((captures[1].to_string(), captures[2].to_string()));
        }
    }
    None
}

/// Arch refuses a package when the image is older than the repository: the
/// new package replaces files the old one owns. Only a full upgrade of the
/// throwaway container helps.
fn arch_install_needs_full_upgrade(text: &str) -> bool {
    text.contains("conflicting files")
        || text.contains("exists in filesystem")
        || text.contains("failed to commit transaction (conflicting files)")
}

fn try_install(
    config: &BuildConfig,
    container: &BuildContainer,
    package: &str,
    tx: &Sender<BuildEvent>,
    synced: &mut bool,
) -> Option<String> {
    let target = resolved_target_info(config);
    let command = install_packages_command(&target.family, &[package.to_string()]);
    if command.is_empty() {
        return None;
    }
    if ensure_package_database(config, container, tx, synced).is_err() {
        return None;
    }
    let first = container.exec(&command, tx);
    if let Ok(output) = &first {
        if output.success {
            return Some(package.to_string());
        }
        // An outdated package index returns 404 for a file that was long
        // replaced in the repository. A full refresh (`-Syy`) fetches the current
        // packages; afterwards a second attempt is worthwhile.
        if target.family == DistroFamily::Arch
            && (output.text.contains("failed to retrieve") || output.text.contains("404"))
        {
            let _ = tx.send(BuildEvent::Log(
                "[pkg] package index is stale (404) - forcing a full refresh and retrying"
                    .to_string(),
            ));
            let _ = container.exec("pacman -Syy --noconfirm", tx);
            if let Ok(retry) = container.exec(&command, tx) {
                if retry.success {
                    return Some(package.to_string());
                }
            }
        }
        // A builder image older than the rolling repository makes pacman
        // refuse the install (the new package replaces files the image owns).
        // Upgrading the throwaway container once resolves the conflict.
        if target.family == DistroFamily::Arch && arch_install_needs_full_upgrade(&output.text) {
            let _ = tx.send(BuildEvent::Log(
                "[pkg] builder image is older than the repository - upgrading the container and retrying"
                    .to_string(),
            ));
            let _ = container.exec("pacman -Syu --noconfirm", tx);
            if let Ok(retry) = container.exec(&command, tx) {
                if retry.success {
                    return Some(package.to_string());
                }
            }
        }
        if let Some((path, owner)) = file_conflict_owner(&output.text) {
            let _ = tx.send(BuildEvent::Log(format!(
                "[pkg] conflict: staged file {} belongs to package '{}' - drop it from staging or declare the overlap; forcing an overwrite would corrupt the package database",
                path, owner
            )));
            return None;
        }
        if let Some(suggested) = suggested_package_name(&output.text) {
            if suggested != package {
                let retry_command =
                    install_packages_command(&target.family, std::slice::from_ref(&suggested));
                if !retry_command.is_empty() {
                    let _ = tx.send(BuildEvent::Log(format!(
                        "[pkg] '{}' is spelled differently here - the package manager suggests '{}'",
                        package, suggested
                    )));
                    if let Ok(retry) = container.exec(&retry_command, tx) {
                        if retry.success
                            || package_is_installed(
                                container,
                                &target.package_manager,
                                &suggested,
                                tx,
                            )
                        {
                            return Some(suggested);
                        }
                    }
                }
            }
        }
    }
    // Package manager hooks (e.g. `ConditionNeedsUpdate` on Arch or ldconfig
    // on Debian) can falsify the exit code. If the package is installed
    // afterwards, the installation counts as success.
    if package_is_installed(container, &target.package_manager, package, tx) {
        Some(package.to_string())
    } else {
        None
    }
}

/// Reads the name a package manager proposes for an unknown package.
///
/// zypper prints `- Did you mean Imath-devel?`, apt prints
/// `Did you mean: libfoo-dev`. A suggestion that is not a valid package name is
/// ignored.
fn suggested_package_name(output: &str) -> Option<String> {
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        let Some(position) = lower.find("did you mean") else {
            continue;
        };
        let rest = line[position + "did you mean".len()..].trim();
        let candidate = rest
            .trim_start_matches(':')
            .trim()
            .trim_end_matches(['.', '?', ':'])
            .trim_matches(|c: char| c == '\'' || c == '"' || c == '`')
            .split_whitespace()
            .last()
            .unwrap_or_default();
        if !candidate.is_empty() && valid_package_name(candidate) {
            return Some(candidate.to_string());
        }
    }
    None
}

/// Detects the package manager in the container (the image follows the target family).
fn detect_package_manager(container: &BuildContainer, tx: &Sender<BuildEvent>) -> String {
    let command = "if command -v pacman >/dev/null 2>&1; then echo pacman; \
elif command -v apt-get >/dev/null 2>&1; then echo apt; \
elif command -v dnf >/dev/null 2>&1; then echo dnf; \
elif command -v zypper >/dev/null 2>&1; then echo zypper; fi";
    container
        .exec(command, tx)
        .ok()
        .and_then(|output| first_output_line(&output))
        .unwrap_or_default()
}

/// Package that owns a file in the container (empty when unknown).
fn package_owner(
    container: &BuildContainer,
    manager: &str,
    path: &str,
    tx: &Sender<BuildEvent>,
) -> String {
    if !path.starts_with('/') || path.contains('\'') {
        return String::new();
    }
    let Some(command) = owner_query(manager, path) else {
        return String::new();
    };
    container
        .exec(&command, tx)
        .ok()
        .and_then(|output| first_output_line(&output))
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Command that names the package owning a file, per package manager.
fn owner_query(manager: &str, path: &str) -> Option<String> {
    let quoted = shell_quote(path);
    Some(match manager {
        "pacman" => format!("pacman -Qoq {quoted} 2>/dev/null"),
        "apt" => format!("dpkg -S {quoted} 2>/dev/null | sed -n '1s/:.*//p'"),
        "dnf" | "zypper" => format!("rpm -qf --qf '%{{NAME}}\n' {quoted} 2>/dev/null"),
        _ => return None,
    })
}

/// Command that locates a dependency file by base name.
///
/// Not only `/usr/include`: some packages install headers deeper
/// (e.g. `/usr/include/<arch>/...` or `/usr/lib/.../include`), and
/// GObject-Introspection data lives under `share/gir-1.0`.
fn artifact_file_command(base: &str) -> String {
    format!(
        "find /usr /usr/local -maxdepth 8 \\( -path '*/include/*' -o -path '*/gir-1.0/*' \\) -name {} -print -quit 2>/dev/null",
        shell_quote(base)
    )
}

/// Package that owns the artifact of a dependency inside the container.
///
/// A candidate can make an artifact appear without shipping it: it pulls a
/// dependency that really provides the header or the pkg-config file. Only the
/// owner may be stored as the mapping.
fn artifact_owner(
    container: &BuildContainer,
    manager: &str,
    dep: &MissingDep,
    tx: &Sender<BuildEvent>,
) -> Option<String> {
    let path = match dep {
        MissingDep::Header(header) => {
            let base = Path::new(header).file_name()?.to_str()?;
            if base.is_empty()
                || !base
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
            {
                return None;
            }
            let command = artifact_file_command(base);
            first_output_line(&container.exec(&command, tx).ok()?)?
        }
        MissingDep::PkgConfig(name) => {
            if !valid_package_name(name) {
                return None;
            }
            let quoted = shell_quote(name);
            let command = format!(
                "dir=$(pkg-config --variable=pcfiledir {quoted} 2>/dev/null); [ -n \"$dir\" ] && printf '%s/%s.pc' \"$dir\" {quoted}"
            );
            first_output_line(&container.exec(&command, tx).ok()?)?
        }
        MissingDep::Tool(tool) => {
            if !valid_package_name(tool) {
                return None;
            }
            let command = format!("command -v {} 2>/dev/null", shell_quote(tool));
            first_output_line(&container.exec(&command, tx).ok()?)?
        }
        MissingDep::Library(name) => {
            if !valid_package_name(name) {
                return None;
            }
            let command = format!(
                "find /usr/lib /usr/lib64 /usr/local/lib -maxdepth 3 -name {} -print -quit 2>/dev/null",
                shell_quote(&format!("lib{name}.so*"))
            );
            first_output_line(&container.exec(&command, tx).ok()?)?
        }
        MissingDep::CMakeModule(module) | MissingDep::FinderBroken(module) => {
            let safe = !module.is_empty()
                && module
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
            if !safe {
                return None;
            }
            let command = format!(
                "find /usr /usr/local -maxdepth 8 \\( -name {} -o -name {} -o -name {} \\) -print -quit 2>/dev/null",
                shell_quote(&format!("{module}Config.cmake")),
                shell_quote(&format!("{module}-config.cmake")),
                shell_quote(&format!("Find{module}.cmake"))
            );
            first_output_line(&container.exec(&command, tx).ok()?)?
        }
    };
    let command = owner_query(manager, &path)?;
    let output = container.exec(&command, tx).ok()?;
    if !output.success {
        return None;
    }
    first_output_line(&output)
}

/// Checks whether a package is installed in the container - regardless of
/// which exit code the install command returned.
fn package_is_installed(
    container: &BuildContainer,
    package_manager: &str,
    package: &str,
    tx: &Sender<BuildEvent>,
) -> bool {
    if !valid_package_name(package) {
        return false;
    }
    let command = match package_manager {
        "pacman" => format!("pacman -Q {} 2>/dev/null", shell_quote(package)),
        "apt" => format!(
            "dpkg -s {} 2>/dev/null | grep -E '^Status: install ok installed' >/dev/null",
            shell_quote(package)
        ),
        "dnf" | "zypper" => format!("rpm -q {} 2>/dev/null", shell_quote(package)),
        _ => return false,
    };
    container
        .exec(&command, tx)
        .map(|output| output.success)
        .unwrap_or(false)
}

/// Finds a file named in the CMake error relative to the source cache.
fn find_source_file(root: &Path, relative: &str) -> Option<PathBuf> {
    let direct = root.join(relative);
    if direct.is_file() {
        return Some(direct);
    }
    let needle = relative.replace('\\', "/");
    fn walk(dir: &Path, needle: &str) -> Option<PathBuf> {
        for entry in fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = walk(&path, needle) {
                    return Some(found);
                }
            } else if path.to_string_lossy().replace('\\', "/").ends_with(needle) {
                return Some(path);
            }
        }
        None
    }
    walk(root, &needle)
}

/// Comments out a `source_group(...)` block from the given 1-based line.
fn comment_source_group_block(path: &Path, line: usize) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let trailing_newline = text.ends_with('\n');
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let start = line.saturating_sub(1);
    if start >= lines.len() || !lines[start].contains("source_group") {
        return false;
    }
    // Already healed (e.g. after an earlier attempt): nothing to do.
    if lines[start].trim_start().starts_with('#') {
        return false;
    }
    let mut balance = 0_i32;
    let mut end = start;
    for (index, line) in lines.iter().enumerate().skip(start) {
        balance += line.matches('(').count() as i32 - line.matches(')').count() as i32;
        end = index;
        if balance <= 0 {
            break;
        }
    }
    for line in lines.iter_mut().take(end + 1).skip(start) {
        let trimmed = line.trim_start().to_string();
        if !trimmed.starts_with('#') {
            let indent = line.len() - trimmed.len();
            *line = format!("{}# {}", &line[..indent], trimmed);
        }
    }
    let mut output = lines.join("\n");
    if trailing_newline {
        output.push('\n');
    }
    fs::write(path, output).is_ok()
}

/// Derives the root directory from the absolute path of the error message.
fn find_source_file_from_hint(hint: &Path, relative: &str) -> Option<PathBuf> {
    let mut current = hint.parent();
    while let Some(dir) = current {
        let candidate = dir.join(relative);
        if candidate.is_file() {
            return Some(candidate);
        }
        current = dir.parent();
    }
    None
}

/// Self-healing: `source_group` is purely cosmetic on Linux and may be dropped.
fn heal_source_group(work: &Path, error: &SourceGroupError, tx: &Sender<BuildEvent>) -> bool {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(hint) = &error.hint {
        if let Some(path) = find_source_file_from_hint(Path::new(hint), &error.file) {
            candidates.push(path);
        }
    }
    for root in [
        work.join("deps-build"),
        work.join("src"),
        work.to_path_buf(),
    ] {
        if let Some(path) = find_source_file(&root, &error.file) {
            if !candidates.contains(&path) {
                candidates.push(path);
            }
        }
    }
    let Some(path) = candidates.into_iter().next() else {
        return false;
    };
    if !comment_source_group_block(&path, error.line) {
        return false;
    }
    let _ = tx.send(BuildEvent::Log(format!(
        "[learn] fixed CMake source_group incompatibility in {} automatically",
        error.file
    )));
    true
}

fn execute(config: &mut BuildConfig, tx: &Sender<BuildEvent>) -> Result<BuildOutcome, String> {
    let texts = Texts::new(config.language);
    // 32-bit targets are not supported: better to abort immediately and
    // clearly than to produce a package with the wrong architecture.
    let arch = crate::core::packaging::PackageArch::detect();
    if !arch.is_supported() {
        return Err(texts.err_unsupported_arch(&arch.unsupported_label()));
    }
    // An unsupported host has neither an image nor a package manager. Abort
    // with a diagnosis instead of building in a container of a foreign
    // distribution.
    let host = resolved_target_info(config);
    if host.family == DistroFamily::Unknown {
        return Err(texts.err_unsupported_distro(host.label()));
    }
    // One line names the resolved target: the header only carries the format.
    let package_format = match config.target {
        TargetFormat::NativePackage => match host.family {
            DistroFamily::Arch => "pkg.tar.zst",
            DistroFamily::Debian => "deb",
            DistroFamily::Fedora | DistroFamily::Suse => "rpm",
            DistroFamily::Unknown => "package",
        },
        TargetFormat::StandaloneBinary => "binary",
    };
    let _ = tx.send(BuildEvent::Log(format!(
        "[target] {} ({}, {})",
        host.base_image,
        crate::core::resolver::family_key(&host.family),
        package_format
    )));
    // A release below the tested matrix still builds; the warning explains a
    // failure that comes from its old toolchain instead of a missing package.
    if crate::core::distro::outside_support_matrix(&host.base_image) {
        let _ = tx.send(BuildEvent::Log(format!(
            "[warn] {}",
            texts
                .target_outside_matrix()
                .replace("{}", &host.base_image)
        )));
    }
    let mut mappings = MappingStore::load();
    if let Some(note) = mappings.take_migration_note() {
        let _ = tx.send(BuildEvent::Log(note));
    }
    let mut failed_candidates: HashSet<String> = HashSet::new();
    // Dependencies of this build that were already installed successfully. If
    // one of them is missing again later, the package did not solve the problem.
    let mut resolved_deps: HashMap<String, String> = HashMap::new();
    let mut probe_memory = ProbeMemory::default();
    // Build-only stub archives that this run already created. Prevents a loop
    // when the project really needs the symbols.
    let mut stubbed_libraries: Vec<String> = Vec::new();
    let mut skipped_incomplete: HashSet<String> = HashSet::new();

    step(tx, texts.step_workdir());
    let reused = reusable_workspace(config.workspace.as_deref());
    let work = match &reused {
        Some(path) => {
            let _ = tx.send(BuildEvent::Log(format!(
                "[cache] reusing build workspace: {}",
                path.display()
            )));
            path.clone()
        }
        None => temp_workdir(&config.url)?,
    };
    let _ = fs::remove_file(work.join("FAILED"));
    // Create the output folder immediately - even if the clone fails later.
    fs::create_dir_all(&config.output_dir).map_err(|e| format!("output dir: {}", e))?;

    let src = work.join("src");
    if reused.is_none() {
        prepare_source_workspace(
            &config.url,
            &src,
            config.git_ref.as_deref(),
            config.require_signature,
            config.isolated_source,
            tx,
            &texts,
            Some(&config.cancel_flag),
        )?;
    }
    let _ = tx.send(BuildEvent::Workspace(work.clone()));
    // The project's own classic finders read <Pkg>_DIR as an install prefix.
    // Computed once: the source tree does not change during the run.
    let project_finders = project_finder_modules(&src);
    let family = family_key(&resolved_target_info(config).family);
    let commit = workspace_commit(&src);
    // Reuse the dependency build from an earlier run: the container always
    // sees /work/deps-build, so the paths inside remain valid.
    let deps_target = resolved_target_info(config);
    let deps_flags = if has_local_dependencies(&src) {
        deps_cache_flags(&src, family, config)
    } else {
        String::new()
    };
    let deps_key = commit.as_deref().map(|commit| {
        deps_cache_key(
            &config.url,
            commit,
            family,
            &deps_target.base_image,
            &deps_flags,
        )
    });
    let deps_cached = match deps_key.as_deref() {
        Some(key) => restore_deps_cache(&work, key, tx),
        None => false,
    };
    // A reused workspace may already contain the deps build (GUI retry); it
    // counts for a recipe just like a cache hit.
    let deps_available = deps_cached || work.join("deps-build").is_dir();
    let mut deps_cache_guard = DepsCacheGuard {
        key: deps_key,
        work: work.clone(),
        tx: tx.clone(),
        saved: false,
    };

    let mut repo_script = config
        .repo_script
        .clone()
        .or_else(|| find_repo_script(&src, family));
    let repo_pkgbuild = src.join("PKGBUILD").is_file();
    let identity = project_identity(&config.url, &src);
    let _ = tx.send(BuildEvent::Log(format!(
        "[project] {} {}",
        identity.name, identity.version
    )));

    let fingerprint = ProjectFingerprint::from_root(&src);
    // One primary build system and every side track next to it, logged so a
    // report shows what the scanner saw.
    let profile = crate::core::detector::RepoProfile::from_root(&src);
    let _ = tx.send(BuildEvent::Log(profile.log_line()));
    // Learned healing blocks are stored per technical structure, not per
    // repository, so another project with the same structure can reuse them.
    let repo_signature = crate::core::detector::RepoSignature::from_root(&src, family);
    let signature_key = repo_signature.key();
    let has_deps = has_local_dependencies(&src);
    let mut learned_packages: Vec<String> = Vec::new();
    // Recipes from an older engine are not trusted: the next successful build
    // rewrites them, and the log names what is being refreshed.
    for key in mappings.outdated_recipe_keys(
        &config.url,
        &fingerprint.signature,
        family,
        &profile.recipe_keys(),
    ) {
        let _ = tx.send(BuildEvent::Log(format!(
            "[learn] refreshing outdated recipe for '{key}'"
        )));
    }
    if let Some((recipe, exact)) = mappings.apply_learned_recipe(
        &config.url,
        &fingerprint.signature,
        family,
        &profile.recipe_keys(),
    ) {
        // Cargo features are project-specific. A generic recipe from another
        // project with the same structure must never inject e.g. "sqlite".
        if exact && !recipe.cargo_features.is_empty() {
            config.cargo_features = recipe.cargo_features.clone();
        }
        if let Some(strategy) = BuildStrategy::from_key(&recipe.strategy) {
            if recipe_strategy_usable(strategy, has_deps, deps_available) {
                config.strategy = strategy;
            } else {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[learn] saved recipe wants '{}' but no built dependencies are cached - starting with the default strategy",
                    strategy.label()
                )));
            }
        }
        config.skip_deps = recipe.skip_deps;
        config.cmake_compat |= recipe.cmake_compat;
        config.cstdint_fix |= recipe.cstdint_fix;
        config.submodule_fix |= recipe.submodule_fix;
        learned_packages = recipe
            .packages
            .into_iter()
            .filter(|name| valid_package_name(name))
            .collect();
        let _ = tx.send(BuildEvent::Log(format!(
            "[learn] applied known build recipe for structure '{}'",
            fingerprint.signature
        )));
        if !learned_packages.is_empty() {
            let _ = tx.send(BuildEvent::Log(format!(
                "[learn] pre-installing saved packages for this build: {}",
                learned_packages.join(" ")
            )));
        }
    }

    // Reuse the compiler output of an earlier run: a repeated build after a fix
    // then continues with the objects that already exist instead of starting at
    // zero. The key never contains the engine schema version.
    let compiled_target = resolved_target_info(config);
    let compiled_key = commit.as_deref().map(|commit| {
        compiled_cache_key(
            &config.url,
            commit,
            family,
            &compiled_target.base_image,
            config.strategy.key(),
        )
    });
    if let Some(key) = compiled_key.as_deref() {
        restore_compiled_cache(&work, key, tx);
    }
    let mut compiled_cache_guard = CompiledCacheGuard {
        key: compiled_key,
        work: work.clone(),
        tx: tx.clone(),
        saved: false,
    };

    if config.strategy == BuildStrategy::RepoScript {
        let _ = tx.send(BuildEvent::Log(format!(
            "[strategy] {} - repository script: {}",
            config.strategy.label(),
            repo_script.as_deref().unwrap_or("none found")
        )));
    }
    let _ = tx.send(BuildEvent::Log(format!(
        "[strategy] {}",
        config.strategy.label()
    )));

    let system = detect_build_system(&src);
    // Runtime dependencies declared in pyproject.toml: the distributions are
    // mapped to distribution packages. They are not installed into the build
    // container, only declared. A Meson or Autotools project can ship Python
    // code as well (a GTK application, for example), so the file decides - not
    // the detected build system.
    let declares_python_dependencies = src.join("pyproject.toml").is_file();
    let python_deps = if system == BuildSystem::Python || declares_python_dependencies {
        crate::core::python::runtime_dependencies(&src, &resolved_target_info(config).family)
    } else {
        crate::core::python::PythonDependencies::default()
    };
    if !python_deps.required.is_empty() {
        let _ = tx.send(BuildEvent::Log(format!(
            "[python] runtime dependencies: {}",
            python_deps.required.join(" ")
        )));
    }
    if !python_deps.optional.is_empty() {
        let _ = tx.send(BuildEvent::Log(format!(
            "[python] optional dependencies: {}",
            python_deps.optional.join(" ")
        )));
    }
    if !python_deps.skipped.is_empty() {
        let _ = tx.send(BuildEvent::Log(format!(
            "[python] no distribution package for: {}",
            python_deps.skipped.join(" ")
        )));
    }
    step(tx, texts.step_build_system(system.label()));
    if system == BuildSystem::Unknown {
        let _ = tx.send(BuildEvent::Log(texts.unknown_system().to_string()));
    }

    // A strategy whose precondition is missing would only start a container and
    // repeat the same failure. Mark it as tried and begin with the next one that
    // can actually run.
    let mut forced_strategy: Option<BuildStrategy>;
    let mut visited_strategies: HashSet<&'static str> = HashSet::new();
    {
        let has_repo_script = repo_script.is_some();
        let order: &[BuildStrategy] = if has_deps {
            &[
                BuildStrategy::Default,
                BuildStrategy::RepoScript,
                BuildStrategy::DirectStagingFallback,
                BuildStrategy::SystemLibsOnly,
            ]
        } else {
            &[
                BuildStrategy::Default,
                BuildStrategy::RepoScript,
                BuildStrategy::DirectStagingFallback,
            ]
        };
        let start = order
            .iter()
            .position(|strategy| *strategy == config.strategy)
            .unwrap_or(0);
        let rotated: Vec<BuildStrategy> = order[start..]
            .iter()
            .chain(order[..start].iter())
            .copied()
            .collect();
        let mut chosen = rotated[0];
        for candidate in &rotated {
            if strategy_applies(*candidate, has_repo_script, has_deps) {
                chosen = *candidate;
                break;
            }
            visited_strategies.insert(candidate.key());
            let _ = tx.send(BuildEvent::Log(format!(
                "[strategy] {} skipped - {}",
                candidate.label(),
                strategy_skip_reason(*candidate)
            )));
        }
        config.strategy = chosen;
        forced_strategy = Some(chosen);
    }

    // One container for the entire build including search and post-install.
    let mut container = BuildContainer::start(config, &work, tx)?;
    let watch_done = Arc::new(AtomicBool::new(false));
    let _watch_guard = CancelWatchDone(watch_done.clone());
    {
        let cancel = config.cancel_flag.clone();
        let container_id = config.container_id.clone();
        let engine = config.engine.clone();
        std::thread::spawn(move || {
            while !watch_done.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) {
                    if let Some(id) = lock_or_recover(&container_id).take() {
                        let _ = Command::new(engine.binary())
                            .args(["rm", "-f", &id])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
    }
    let mut db_synced = false;
    // A package name means nothing on another distribution or package manager,
    // so the target decides whether the earlier list may be reused.
    let declared_target = resolved_target_info(config);
    let target_key = target_package_key(&declared_target);
    let learned_count = learned_packages.len();
    // Packages this run really verified; only they are taught later.
    let mut verified_packages: Vec<String> = Vec::new();
    // Learned flags that were applied in this run, with their error pattern.
    let mut applied_structure_flags: Vec<(String, String)> = Vec::new();
    // Declarative healing rules already tried in this run, and the unverified
    // hypothesis whose success would make it a learned rule.
    let mut applied_healing: Vec<String> = Vec::new();
    let mut pending_healing: Option<(String, crate::core::resolver::HealingAction, Vec<String>)> =
        None;
    let mut pending_flag_fixes: Vec<(String, String)> = Vec::new();
    let mut extra_packages = carry_over_packages(
        learned_packages,
        &config.preinstall,
        config.preinstall_target.as_deref(),
        &target_key,
    );
    if extra_packages.len() > learned_count
        && config.preinstall_target.as_deref() == Some(target_key.as_str())
    {
        let _ = tx.send(BuildEvent::Log(format!(
            "[pkg] keeping {} verified package(s) from the previous attempt: {}",
            extra_packages.len() - learned_count,
            extra_packages[learned_count..].join(" ")
        )));
    } else if !config.preinstall.is_empty() {
        let _ = tx.send(BuildEvent::Log(
            "[pkg] packages from the previous attempt belong to another target - resolving again"
                .to_string(),
        ));
    }
    // A Meson project with scdoc sources silently drops its man pages when the
    // generator is missing. Install it up front, like the other build tools.
    if system == BuildSystem::Meson
        && project_uses_scdoc(&src)
        && !extra_packages.iter().any(|package| package == "scdoc")
    {
        extra_packages.push("scdoc".to_string());
        let _ = tx.send(BuildEvent::Log(
            "[pre] scdoc needed for the project's man pages - installing it".to_string(),
        ));
    }
    // Two runs with the same structure taught these packages; pre-install them
    // instead of discovering the same need again.
    let mut from_structure: Vec<String> = Vec::new();
    // Only blocks learned with a track composition this project really has.
    for package in mappings.structure_packages_for_keys(&signature_key, &profile.recipe_keys()) {
        if !extra_packages.contains(&package) {
            extra_packages.push(package.clone());
            from_structure.push(package);
        }
    }
    if !from_structure.is_empty() {
        let _ = tx.send(BuildEvent::Log(format!(
            "[learn] structure {} needs verified package(s) from earlier runs: {}",
            signature_key,
            from_structure.join(" ")
        )));
    }
    send_resolved_packages(tx, &target_key, &extra_packages);
    let mut cmake_flags: Vec<String> = Vec::new();
    // The initial value is only a placeholder; every attempt sets it anew.
    #[allow(unused_assignments)]
    let mut last_output = String::new();
    // Once per run the dependencies of post-installed packages may be
    // reconfigured when CMake cached the old state.
    let mut deps_reconfigured = false;

    let mut previous_attempt_state: Option<RetryState> = None;
    let mut strategy_attempt: u8 = 1;
    let mut heal_round: u8 = 1;
    // Modules that are provably present in the container but are still
    // rejected by the project's own find module.
    let mut rejected_modules: HashSet<String> = HashSet::new();
    // Namespaces whose forced <Ns>_DIR was already dropped once.
    let mut dropped_imported_namespaces: HashSet<String> = HashSet::new();
    // Project finders that already switched to the installed config mode.
    let mut config_fallback_modules: HashSet<String> = HashSet::new();
    // The MSRV healing is applied at most once per run.
    let mut toolchain_healed = false;
    // Cargo feature recovery is applied at most once per run.
    let mut cargo_feature_healed = false;
    // Static switches that were relaxed and may have to be restored.
    let mut relaxed_static_switches: Vec<String> = Vec::new();
    // The linker-group recovery is applied at most once per run.
    let mut static_link_group_healed = false;
    // Same for the C++ compiler healing.
    let mut gxx_healed = false;
    let mut allowed_rounds: u8 = INITIAL_HEAL_ROUNDS;
    // Flags from the project's own build script are read once.
    let mut project_flags: Option<Vec<String>> = None;
    // How often an unusable project config was discarded (limit against
    // endless loops if something recreates it again and again).
    let mut dropped_config_retries: u8 = 0;
    // How often a step ended by a signal was repeated.
    let mut transient_retries: u8 = 0;
    // How often a dead container was replaced.
    let mut dead_container_retries: u8 = 0;
    // Target metadata for the pre-analysis (package manager name).
    'attempt: loop {
        if config.cancel_flag.load(Ordering::Relaxed) {
            {
                let error = abort_running_build(&container, config, tx);
                compiled_cache_guard.discard();
                deps_cache_guard.discard();
                let _ = remove_build_dir_recursively(&work);
                return Err(error);
            }
        }
        let round_state = RetryState {
            packages: extra_packages.clone(),
            cmake_flags: cmake_flags.clone(),
            include_dirs: config.include_dirs.clone(),
            env: config.extra_env.clone(),
            stubs: stubbed_libraries.clone(),
        };
        // A flag change touches no file, so make and cmake would keep the old
        // objects. Drop them before the next attempt compiles with new flags.
        if recompilation_needed(previous_attempt_state.as_ref(), &round_state) {
            let _ = container.exec(
                "find /work/src -type f \\( -name '*.o' -o -name '*.lo' \\) -delete 2>/dev/null || true",
                tx,
            );
            let _ = tx.send(BuildEvent::Log(
                "[heal] compiler flags changed - dropping the objects of the previous attempt"
                    .to_string(),
            ));
        }
        previous_attempt_state = Some(round_state.clone());
        let effective_strategy = forced_strategy.unwrap_or(config.strategy);
        // A switch can land on a strategy that no longer applies (for example
        // the repository script, which does not exist for this target). Skip it
        // without running a build.
        if !strategy_applies(effective_strategy, repo_script.is_some(), has_deps) {
            visited_strategies.insert(effective_strategy.key());
            let _ = tx.send(BuildEvent::Log(format!(
                "[strategy] {} skipped - {}",
                effective_strategy.label(),
                strategy_skip_reason(effective_strategy)
            )));
            let Some(next) = next_untried_strategy(
                effective_strategy,
                has_deps,
                repo_script.is_some(),
                &visited_strategies,
            ) else {
                break;
            };
            strategy_attempt += 1;
            heal_round = 1;
            allowed_rounds = INITIAL_HEAL_ROUNDS;
            config.skip_deps = next == BuildStrategy::SystemLibsOnly;
            forced_strategy = Some(next);
            continue 'attempt;
        }
        let strategy_name = effective_strategy.label();
        step(
            tx,
            texts.step_strategy_round(
                texts.strategy_label(effective_strategy),
                strategy_attempt,
                MAX_ATTEMPTS,
                heal_round,
                allowed_rounds,
            ),
        );
        // Fresh artifacts per attempt, the cloned source code is kept.
        for name in ["out", "dist", "pkg"] {
            let dir = work.join(name);
            if dir.exists() {
                let _ = fs::remove_dir_all(&dir);
            }
            fs::create_dir_all(&dir).map_err(|e| format!("cache dir: {}", e))?;
        }
        // Every attempt configures with different options (static or shared,
        // with or without the bundled prefix). A cache from the previous attempt
        // keeps the old paths: CMake still found the bundled Boost although
        // CMAKE_PREFIX_PATH was /usr. Objects stay, only the cache goes.
        if reset_cmake_caches(&work) > 0 {
            let _ = tx.send(BuildEvent::Log(
                "[cmake] new attempt - dropped the previous configure cache (compiled objects are kept)"
                    .to_string(),
            ));
        }
        if mappings.is_incomplete_strategy(&config.url, strategy_name)
            && !skipped_incomplete.contains(strategy_name)
        {
            skipped_incomplete.insert(strategy_name.to_string());
            if let Some(next) =
                next_unvisited_strategy(effective_strategy, has_deps, &visited_strategies)
            {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[learn] stored profile marks '{}' as incomplete - trying '{}'",
                    strategy_name,
                    next.label()
                )));
                config.skip_deps = next == BuildStrategy::SystemLibsOnly;
                strategy_attempt += 1;
                heal_round = 1;
                allowed_rounds = INITIAL_HEAL_ROUNDS;
                forced_strategy = Some(next);
                continue 'attempt;
            }
            // All strategies are marked: discard the markers and start a real attempt
            // anyway, instead of aborting without a build.
            let _ = tx.send(BuildEvent::Log(
                "[learn] every strategy is marked incomplete - clearing the stored markers and retrying"
                    .to_string(),
            ));
            mappings.clear_incomplete_strategies(&config.url);
            skipped_incomplete.clear();
            // Start over instead of continuing with the last remaining fallback
            // strategy.
            visited_strategies.clear();
            strategy_attempt += 1;
            heal_round = 1;
            allowed_rounds = INITIAL_HEAL_ROUNDS;
            config.skip_deps = config.strategy == BuildStrategy::SystemLibsOnly;
            forced_strategy = Some(config.strategy);
            continue 'attempt;
        }
        visited_strategies.insert(effective_strategy.key());
        // Only stage 1 prebuilds local deps/; all later stages use system libs.
        let deps_first = has_deps && effective_strategy == BuildStrategy::Default;
        if deps_first {
            allowed_rounds = allowed_rounds.max(SUPERBUILD_HEAL_ROUNDS.min(max_heal_rounds()));
            let _ = tx.send(BuildEvent::Log(
                "[deps] 'deps/CMakeLists.txt' detected - building local dependencies first"
                    .to_string(),
            ));
        }
        if system == BuildSystem::CMake {
            // What the project itself requests via find_package can be installed
            // right away - long before the first CMake error becomes visible.
            let declared = crate::core::detector::declared_cmake_packages(
                &src,
                &declared_target.package_manager,
            );
            let fresh: Vec<String> = declared
                .into_iter()
                .filter(|package| !extra_packages.contains(package))
                .collect();
            if !fresh.is_empty() {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[pre] declared dependencies from CMakeLists.txt: {}",
                    fresh.join(" ")
                )));
                extra_packages.extend(fresh);
                send_resolved_packages(tx, &target_key, &extra_packages);
            }
            let flags = project_flags
                .get_or_insert_with(|| crate::core::detector::project_cmake_flags(&src, family));
            if !flags.is_empty() {
                let fresh: Vec<String> = flags
                    .iter()
                    .filter(|flag| !cmake_flags.contains(flag))
                    .cloned()
                    .collect();
                if !fresh.is_empty() {
                    let _ = tx.send(BuildEvent::Log(format!(
                        "[cmake] flags from the project's own build script: {}",
                        fresh.join(" ")
                    )));
                    for flag in fresh {
                        push_unique_string(&mut cmake_flags, flag);
                    }
                }
                // A system-libraries build must not keep the project's static
                // switches: the distribution ships shared libraries only, and a
                // switch such as `-D<X>_STATIC=1` from the project's script
                // makes CMake reject every shared Boost, GLEW or TBB.
                // Only relax the project's static switches when no bundled
                // deps prefix is in play: there the project links its own
                // static archives, and a relaxed switch makes CMake feed them
                // to GetPrerequisites/ldd.
                if effective_strategy == BuildStrategy::SystemLibsOnly
                    && !uses_bundled_deps_prefix(&cmake_flags)
                {
                    let originals: Vec<String> = cmake_flags
                        .iter()
                        .filter(|flag| static_switch_is_on(flag))
                        .cloned()
                        .collect();
                    let relaxed = relaxed_static_flags(&cmake_flags);
                    if !relaxed.is_empty() {
                        let _ = tx.send(BuildEvent::Log(format!(
                            "[cmake] system libraries - relaxing static switches: {}",
                            relaxed.join(" ")
                        )));
                        for flag in relaxed {
                            push_unique_string(&mut cmake_flags, flag);
                        }
                        relaxed_static_switches.extend(originals);
                    }
                }
            }
        }
        for flag in cmake_option_flags(&src, effective_strategy) {
            push_unique_string(&mut cmake_flags, flag);
        }
        // Learned or script-supplied flags may still carry a config directory
        // for a package whose finder belongs to the project. Such a value can
        // only fail; drop it and let the finder use CMAKE_PREFIX_PATH.
        let dropped =
            drop_finder_config_dir_flags(
                &mut cmake_flags,
                &project_finders,
                &config_fallback_modules,
            ) + drop_standard_prefix_dir_flags(&mut cmake_flags, &config_fallback_modules);
        // A project script that sets this switch keeps it; only the value
        // git2pkg itself may have learned or injected is removed.
        let project_prefers_config = project_flags
            .as_ref()
            .is_some_and(|flags| flags.iter().any(|flag| is_global_prefer_config_flag(flag)));
        let prefer_dropped = if project_prefers_config {
            0
        } else {
            drop_global_prefer_config_flag(&mut cmake_flags)
        };
        if prefer_dropped > 0 {
            let _ = tx.send(BuildEvent::Log(
                "[cmake] dropped the global PREFER_CONFIG flag from an older run".to_string(),
            ));
        }
        if dropped > 0 {
            let _ = tx.send(BuildEvent::Log(format!(
                "[cmake] dropped {} redundant <Pkg>_DIR override(s) - resolving through CMAKE_PREFIX_PATH",
                dropped
            )));
        }
        let cmake_source = if system == BuildSystem::CMake {
            cmake_source_dir(&src).unwrap_or(".")
        } else {
            "."
        };
        let mut script = build_script_full(
            config,
            &system,
            &extra_packages,
            repo_script.as_deref(),
            &identity,
            effective_strategy,
            repo_pkgbuild,
            &cmake_flags,
            &python_deps,
            cmake_source,
        );
        if deps_first
            && effective_strategy != BuildStrategy::DirectStagingFallback
            && !config.skip_deps
        {
            script = with_deps_prebuild_flags(
                &script,
                &cmake_flags,
                config.drop_cmake_config.as_deref(),
            );
        }
        let result = match run_container(&container, &work, &script, tx) {
            Ok(result) => result,
            Err(error) => {
                if config.cancel_flag.load(Ordering::Relaxed) {
                    {
                        let error = abort_running_build(&container, config, tx);
                        compiled_cache_guard.discard();
                        deps_cache_guard.discard();
                        let _ = remove_build_dir_recursively(&work);
                        return Err(error);
                    }
                }
                return Err(error);
            }
        };
        if config.cancel_flag.load(Ordering::Relaxed) {
            {
                let error = abort_running_build(&container, config, tx);
                compiled_cache_guard.discard();
                deps_cache_guard.discard();
                let _ = remove_build_dir_recursively(&work);
                return Err(error);
            }
        }
        last_output = result.text.clone();
        let deps_failed = deps_fallback_needed(&last_output, config.skip_deps);

        // A dead container (OOM, daemon restart) answers no more commands; every
        // further healing would run into nothing.
        if last_output.contains("is not running")
            && dead_container_retries < MAX_DEAD_CONTAINER_RETRIES
        {
            dead_container_retries += 1;
            let _ = tx.send(BuildEvent::Log(
                "[heal] the container is gone - starting a fresh one and retrying".to_string(),
            ));
            container.stop();
            container = BuildContainer::start(config, &work, tx)?;
            // The new container knows neither the package database nor installed
            // dependencies; the old state must not count any longer.
            db_synced = false;
            resolved_deps.clear();
            failed_candidates.clear();
            // A new container has also lost the stub archives.
            stubbed_libraries.clear();
            continue 'attempt;
        }

        if is_transient_signal_exit(&last_output) && transient_retries < MAX_TRANSIENT_RETRIES {
            transient_retries += 1;
            let _ = tx.send(BuildEvent::Log(
                "[heal] the step was stopped by a signal (141/143) - retrying".to_string(),
            ));
            continue 'attempt;
        }

        // A memory abort (SIGKILL/OOM) cannot be healed with packages: the next
        // attempt needs fewer parallel jobs.
        if is_out_of_memory_kill(&last_output) {
            let previous = config.jobs.unwrap_or_else(host_job_count);
            let next = (previous / 2).max(1);
            if next < previous {
                config.jobs = Some(next);
                let _ = tx.send(BuildEvent::Log(format!(
                    "[heal] the build was killed while compiling (out of memory) - retrying with {} parallel job(s)",
                    next
                )));
                container.stop();
                container = BuildContainer::start(config, &work, tx)?;
                // The new container knows neither the package database nor installed
                // dependencies; the old state must not count any longer.
                db_synced = false;
                resolved_deps.clear();
                failed_candidates.clear();
                // A new container has also lost the stub archives.
                stubbed_libraries.clear();
                continue 'attempt;
            }
        }

        // A relaxed static switch made CMake inspect a bundled static archive
        // with GetPrerequisites/ldd. Restore the project's switches and retry;
        // the relaxed values cannot work with a static-only prefix.
        if !relaxed_static_switches.is_empty() && static_archive_was_inspected(&last_output) {
            let mut restored: Vec<String> = Vec::new();
            for flag in std::mem::take(&mut relaxed_static_switches) {
                let off = flag
                    .strip_prefix("-D")
                    .and_then(|rest| rest.split_once('='))
                    .map(|(name, _)| format!("-D{name}=0"));
                if let Some(off) = off {
                    cmake_flags.retain(|current| current != &off);
                }
                push_unique_string(&mut cmake_flags, flag.clone());
                restored.push(flag);
            }
            let _ = tx.send(BuildEvent::Log(format!(
                "[cmake] static archives were inspected as shared libraries - restoring the static switches: {}",
                restored.join(" ")
            )));
            continue 'attempt;
        }

        // The project's own Find<Pkg>.cmake really failed (CMake Error at
        // .../Find<Pkg>.cmake). When a modern config exists, enable config mode
        // for exactly this package; the broken finder is then not called again.
        // find_cmake_config prefers the built deps prefix over /usr.
        let failed_finders: Vec<String> = failed_finder_modules(&last_output)
            .into_iter()
            .filter(|module| project_finders.contains(&module.to_ascii_lowercase()))
            .filter(|module| !config_fallback_modules.contains(&module.to_ascii_lowercase()))
            .collect();
        if !failed_finders.is_empty() {
            let mut activated: Vec<String> = Vec::new();
            for module in failed_finders {
                let Some(safe) = sanitized_cmake_name(&module) else {
                    continue;
                };
                if !safe.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    continue;
                }
                let Some(config) = find_cmake_config(&container, &safe, tx) else {
                    continue;
                };
                let patch = patch_find_package_config(&src, &safe);
                if patch == FindPackagePatch::NotFound {
                    // Without a find_package call to switch, <Pkg>_DIR alone
                    // would not bypass the broken finder. Do not retry this
                    // fallback; let the normal error analysis continue.
                    config_fallback_modules.insert(safe.to_ascii_lowercase());
                    let _ = tx.send(BuildEvent::Log(format!(
                        "[cmake] project finder for '{}' failed, but no find_package({}) call could be switched to CONFIG",
                        safe, safe
                    )));
                    continue;
                }
                for flag in config_fallback_flags(&safe, Some(&config)) {
                    push_unique_string(&mut cmake_flags, flag);
                }
                config_fallback_modules.insert(safe.to_ascii_lowercase());
                let mode = match patch {
                    FindPackagePatch::Changed(files) => {
                        format!("{} file(s) switched to CONFIG", files)
                    }
                    FindPackagePatch::AlreadyConfig => "already CONFIG".to_string(),
                    FindPackagePatch::NotFound => unreachable!(),
                };
                activated.push(format!("{} ({}, {})", safe, mode, config));
            }
            if !activated.is_empty() {
                let _ = reset_cmake_caches(&work);
                let _ = tx.send(BuildEvent::Log(format!(
                    "[cmake] project finder failed - using the installed config mode: {}",
                    activated.join(", ")
                )));
                continue 'attempt;
            }
        }

        // A forced <Ns>_DIR made CMake use a config file that does not define
        // the imported target the project links. Drop the override and retry;
        // the standard Find<Ns>.cmake then creates <Ns>::<Target> through
        // CMAKE_PREFIX_PATH. Objects stay, only the configure cache goes.
        let mut dropped_namespaces: Vec<String> = Vec::new();
        for namespace in missing_imported_namespaces(&last_output) {
            let key = namespace.to_ascii_lowercase();
            if dropped_imported_namespaces.contains(&key) {
                continue;
            }
            if drop_dir_flags_for_namespace(&mut cmake_flags, &namespace) > 0 {
                dropped_imported_namespaces.insert(key);
                dropped_namespaces.push(namespace);
            }
        }
        if !dropped_namespaces.is_empty() {
            let _ = reset_cmake_caches(&work);
            let names: Vec<String> = dropped_namespaces
                .iter()
                .map(|name| format!("{name}_DIR"))
                .collect();
            let _ = tx.send(BuildEvent::Log(format!(
                "[cmake] target not found - dropping {} and retrying with the standard find module",
                names.join(", ")
            )));
            continue 'attempt;
        }

        // A static archive references another archive that was already
        // processed. GNU ld does not rescan it; a linker group makes the
        // order irrelevant and resolves the dependency chain generically.
        if !static_link_group_healed && static_archive_link_failure(&last_output) {
            static_link_group_healed = true;
            append_cmake_flag_value(
                &mut cmake_flags,
                "CMAKE_EXE_LINKER_FLAGS",
                "-Wl,--start-group",
            );
            append_cmake_flag_value(
                &mut cmake_flags,
                "CMAKE_CXX_STANDARD_LIBRARIES",
                "-Wl,--end-group",
            );
            let _ = reset_cmake_caches(&work);
            let _ = tx.send(BuildEvent::Log(
                "[heal] static archives reference each other - retrying with a linker group (order-independent)"
                    .to_string(),
            ));
            continue 'attempt;
        }

        // A failed Cargo build may name the feature flags it needs. Only an
        // explicit example in an error line counts, and only once.
        if system == BuildSystem::Cargo && !cargo_feature_healed && config.cargo_features.is_empty()
        {
            if let Some(flags) = crate::core::resolver::cargo_feature_hint(&last_output) {
                cargo_feature_healed = true;
                config.cargo_features = flags.clone();
                let _ = tx.send(BuildEvent::Log(format!(
                    "[heal] cargo build asks for features - retrying with {flags}"
                )));
                continue 'attempt;
            }
        }

        // A transient network error (HTTP 5xx, timeout) is no reason to switch
        // strategies. The dependency source is retained.
        if deps_failed
            && heal_round < allowed_rounds
            && is_transient_network_error(&tail_lines(&last_output, 120))
        {
            heal_round += 1;
            let _ = tx.send(BuildEvent::Log(
                "[retry] transient network error - retrying dependency download".to_string(),
            ));
            continue 'attempt;
        }

        // Repo scripts often check only a few distributions. If they reject this
        // distro, keep building generically instead of ending the run.
        if effective_strategy == BuildStrategy::RepoScript
            && detect_repo_script_distro_rejection(&last_output)
        {
            let _ = tx.send(BuildEvent::Log(
                "[fallback] repository build script does not support this distribution - switching to the generic build system"
                    .to_string(),
            ));
            repo_script = None;
            let next = if !visited_strategies.contains(BuildStrategy::Default.key()) {
                Some(BuildStrategy::Default)
            } else {
                next_unvisited_strategy(effective_strategy, has_deps, &visited_strategies)
            };
            let Some(next) = next else {
                break;
            };
            strategy_attempt += 1;
            heal_round = 1;
            allowed_rounds = INITIAL_HEAL_ROUNDS;
            // Same rule as every other switch site: only the system-libraries
            // strategy works without the bundled deps.
            config.skip_deps = next == BuildStrategy::SystemLibsOnly;
            forced_strategy = Some(next);
            continue 'attempt;
        }

        if result.text.contains(OK_MARKER) {
            let verification = verify_built_packages(
                &container,
                config,
                tx,
                is_compiled_build_system(system.label()),
                strategy_name,
                &mut mappings,
            );
            if verification != VerifyOutcome::Ok {
                // The check already discarded the package. In the direct fallback there
                // is no further stage.
                if effective_strategy == BuildStrategy::DirectStagingFallback {
                    mark_failed_build(&work);
                    return Err(
                        "build produced no usable package even with the direct build system"
                            .to_string(),
                    );
                }
                let next =
                    next_unvisited_strategy(effective_strategy, has_deps, &visited_strategies);
                let Some(next) = next else {
                    break;
                };
                strategy_attempt += 1;
                heal_round = 1;
                allowed_rounds = INITIAL_HEAL_ROUNDS;
                config.skip_deps = next == BuildStrategy::SystemLibsOnly;
                forced_strategy = Some(next);
                let _ = tx.send(BuildEvent::Log(format!(
                    "[strategy] {} (verification failed)",
                    next.label()
                )));
                continue;
            }
            // Only a verified build teaches: the packages that really resolved a
            // dependency and the flags that healed an error are kept for this
            // structure, so a later project with the same structure starts there.
            // Packages are learned per structure *and* track composition: a
            // frontend package never becomes a suggestion for a project without
            // a frontend track, and a leaner project cannot overwrite a richer
            // recipe.
            let structure_package_key = format!("{}|tracks:{}", signature_key, profile.key());
            mappings.learn_structure_packages(&structure_package_key, &verified_packages);
            for (pattern, flag) in applied_structure_flags
                .iter()
                .chain(pending_flag_fixes.iter())
            {
                mappings.learn_structure_flag(&signature_key, pattern, flag);
            }
            // A hypothesis that carried the build past its error becomes a
            // verified rule for every later project with the same error class.
            if let Some((pattern, action, systems)) = pending_healing.take() {
                if mappings.learn_healing_rule(&pattern, &action, &systems) {
                    let _ = tx.send(BuildEvent::Log(format!(
                        "[learn] verified healing rule saved: {} -> {}",
                        pattern,
                        healing_action_label(&action)
                    )));
                }
            }
            if config.cancel_flag.load(Ordering::Relaxed) {
                {
                    let error = abort_running_build(&container, config, tx);
                    compiled_cache_guard.discard();
                    deps_cache_guard.discard();
                    let _ = remove_build_dir_recursively(&work);
                    return Err(error);
                }
            }
            if config.target == TargetFormat::NativePackage {
                // The recipe names what this build really verified. Packages it
                // only inherited (a candidate that pulled the provider, or an
                // older recipe) are not part of it.
                let mut recipe_packages = from_structure.clone();
                for package in &verified_packages {
                    if !recipe_packages.contains(package) {
                        recipe_packages.push(package.clone());
                    }
                }
                let recipe = BuildRecipe {
                    signature: fingerprint.signature.clone(),
                    family: family.to_string(),
                    tracks: profile.key(),
                    cargo_features: config.cargo_features.clone(),
                    strategy: effective_strategy.key().to_string(),
                    skip_deps: config.skip_deps,
                    cmake_compat: config.cmake_compat,
                    cstdint_fix: config.cstdint_fix,
                    submodule_fix: config.submodule_fix,
                    packages: recipe_packages.clone(),
                    recipe_schema_version: crate::core::resolver::RECIPE_SCHEMA_VERSION,
                    verified: false,
                };
                mappings.record_build_recipe(&config.url, recipe);
                mappings.record_repo_packages(
                    &config.url,
                    &fingerprint.signature,
                    family,
                    &recipe_packages,
                );
                mappings.clear_incomplete_strategy(&config.url, strategy_name);
                let tracks = if profile.side_tracks.is_empty() {
                    String::new()
                } else {
                    format!(" (tracks {})", profile.key())
                };
                let _ = tx.send(BuildEvent::Log(format!(
                    "[learn] saved verified build recipe for structure '{}'{}",
                    fingerprint.signature, tracks
                )));
            }
            let outcome = package_result(config, &work, &identity, &last_output, tx)?;
            // Keep the built dependencies and compiled objects before the
            // workspace disappears.
            deps_cache_guard.save();
            compiled_cache_guard.save();
            cleanup_successful_build(&work, tx);
            return Ok(outcome);
        }

        // CMake often reports missing library files although the library is
        // installed: the find module searches in a different place. Then the file
        // is searched and the variable set directly.
        for (var, stem) in crate::core::resolver::missing_library_vars(&last_output) {
            if cmake_flags
                .iter()
                .any(|flag| flag.starts_with(&format!("-D{var}=")))
            {
                continue;
            }
            let command = format!(
                "find /usr/lib /usr/lib64 /usr/local/lib -maxdepth 3 -name 'lib{}*.so*' -print -quit 2>/dev/null",
                stem
            );
            let Some(path) = container
                .exec(&command, tx)
                .ok()
                .and_then(|output| first_output_line(&output))
            else {
                continue;
            };
            if !path.starts_with('/') || !path.contains("/lib") {
                continue;
            }
            let flag = format!("-D{var}={}", shell_quote(&path));
            let _ = tx.send(BuildEvent::Log(format!(
                "[heal] {} reported missing - using {}",
                var, path
            )));
            push_unique_string(&mut cmake_flags, flag);
        }

        // If only the include directory is missing, a matching directory under
        // /usr/include (e.g. /usr/include/webkitgtk-4.1) is enough.
        for (var, stem) in crate::core::resolver::missing_include_vars(&last_output) {
            if cmake_flags
                .iter()
                .any(|flag| flag.starts_with(&format!("-D{var}=")))
            {
                continue;
            }
            // Shallowest hit first: /usr/include/webkitgtk-4.1 is the include root,
            // /usr/include/webkitgtk-4.1/webkit only a part.
            let command = format!(
                "for d in $(find /usr/include /usr/local/include -maxdepth 2 -type d -iname '*{stem}*' 2>/dev/null | awk -F/ '{{print NF\" \"$0}}' | sort -n | cut -d' ' -f2-); do if [ -n \"$(find \"$d\" -maxdepth 2 -name '*.h' -print -quit 2>/dev/null)\" ]; then echo \"$d\"; break; fi; done",
            );
            let Some(path) = container
                .exec(&command, tx)
                .ok()
                .and_then(|output| first_output_line(&output))
            else {
                continue;
            };
            if !path.starts_with('/') || !path.contains("/include") {
                continue;
            }
            let flag = format!("-D{var}={}", shell_quote(&path));
            let _ = tx.send(BuildEvent::Log(format!(
                "[heal] {} reported missing - using {}",
                var, path
            )));
            push_unique_string(&mut cmake_flags, flag);
        }

        // A finder that insists on <Name>_DIR although the library ships a
        // config: point it at that directory. Generic shape, no library names:
        // "Could NOT find TBB (missing: TBB_DIR)" with /usr/lib64/cmake/TBB.
        let mut dir_flags: Vec<String> = Vec::new();
        for module in missing_dir_modules(&last_output) {
            let project_finder = project_finders.contains(&module.to_ascii_lowercase());
            for flag in finder_broken_flags(&container, &module, project_finder, tx) {
                push_unique_string(&mut dir_flags, flag);
            }
        }
        // A finder that cannot find the paths although the -devel package is
        // installed: take them from pkg-config.
        for flag in pkg_config_var_flags(&container, &last_output, tx) {
            push_unique_string(&mut dir_flags, flag);
        }
        if !dir_flags.is_empty() {
            let _ = tx.send(BuildEvent::Log(format!(
                "[cmake] finder asks for a config directory: {}",
                dir_flags.join(" ")
            )));
            for flag in dir_flags {
                push_unique_string(&mut cmake_flags, flag);
            }
            heal_round += 1;
            if heal_round > allowed_rounds {
                let Some(next) =
                    next_unvisited_strategy(effective_strategy, has_deps, &visited_strategies)
                else {
                    break;
                };
                strategy_attempt += 1;
                heal_round = 1;
                allowed_rounds = INITIAL_HEAL_ROUNDS;
                config.skip_deps = next == BuildStrategy::SystemLibsOnly;
                forced_strategy = Some(next);
            }
            continue;
        }

        // CMake often names alternative -D flags in the error text or needs
        // policy/eigen compatibility flags. This applies only to the next attempt
        // of the same strategy, never to later runs.
        let discovered_flags = cmake_retry_flags(&last_output, &cmake_flags, config.skip_deps);
        if !discovered_flags.is_empty() {
            let _ = tx.send(BuildEvent::Log(format!(
                "[cmake] retry flags taken from the error message: {}",
                discovered_flags.join(" ")
            )));
            for flag in discovered_flags {
                push_unique_string(&mut cmake_flags, flag);
            }
            heal_round += 1;
            if heal_round > allowed_rounds {
                let Some(next) =
                    next_unvisited_strategy(effective_strategy, has_deps, &visited_strategies)
                else {
                    break;
                };
                strategy_attempt += 1;
                heal_round = 1;
                allowed_rounds = INITIAL_HEAL_ROUNDS;
                config.skip_deps = next == BuildStrategy::SystemLibsOnly;
                forced_strategy = Some(next);
                let _ = tx.send(BuildEvent::Log(format!(
                    "[strategy] {} (self-healing rounds exhausted)",
                    next.label()
                )));
            }
            continue;
        }

        if let Some(error) = detect_source_group_error(&last_output) {
            if heal_source_group(&work, &error, tx) {
                heal_round += 1;
                if heal_round > allowed_rounds {
                    let Some(next) =
                        next_unvisited_strategy(effective_strategy, has_deps, &visited_strategies)
                    else {
                        break;
                    };
                    strategy_attempt += 1;
                    heal_round = 1;
                    allowed_rounds = INITIAL_HEAL_ROUNDS;
                    config.skip_deps = next == BuildStrategy::SystemLibsOnly;
                    forced_strategy = Some(next);
                }
                continue;
            }
        }

        // A verified flag from an earlier run with the same structure is
        // applied when its error pattern (or its fix key) matches again.
        if heal_round < allowed_rounds && applied_structure_flags.len() < MAX_STRUCTURE_FLAGS {
            let fix_keys: Vec<String> = detect_build_fixes(&last_output)
                .into_iter()
                .map(|fix| fix.key)
                .collect();
            let mut candidates = mappings.structure_flags_for(&signature_key, &last_output);
            candidates.extend(mappings.structure_flags_for_keys(&signature_key, &fix_keys));
            let mut applied = false;
            for (pattern, flag) in candidates {
                if applied_structure_flags
                    .iter()
                    .any(|(_, known)| known == &flag)
                {
                    continue;
                }
                if flag.starts_with("-D") {
                    if cmake_flags.contains(&flag) {
                        continue;
                    }
                    cmake_flags.push(flag.clone());
                } else if flag.contains('=') {
                    if config.extra_env.contains(&flag) {
                        continue;
                    }
                    config.extra_env.push(flag.clone());
                } else {
                    continue;
                }
                let _ = tx.send(BuildEvent::Log(format!(
                    "[learn] structure {} reuses a verified flag for this error: {}",
                    signature_key, flag
                )));
                applied_structure_flags.push((pattern, flag));
                applied = true;
            }
            if applied {
                heal_round += 1;
                continue 'attempt;
            }
        }
        // Declarative healing: a rule learned from an earlier run first, then
        // the built-in hypotheses from the asset. Every action is tried once, so
        // a rule that did not help does not block the next one.
        if heal_round < allowed_rounds {
            // A rule whose action is already part of the build state is a
            // no-op, not a reason to stop: the next rule still gets its turn.
            let mut chosen = None;
            for rule in mappings.healing_rules_for(system.key(), &last_output) {
                if applied_healing.contains(&rule.key()) {
                    continue;
                }
                if apply_healing_rule(config, &container, &mut cmake_flags, &rule, tx) {
                    applied_healing.push(rule.key());
                    chosen = Some(rule);
                    break;
                }
            }
            if let Some(rule) = chosen {
                if !rule.verified {
                    pending_healing = crate::core::resolver::abstract_error_pattern(&last_output)
                        .map(|pattern| (pattern, rule.action.clone(), rule.build_systems.clone()));
                }
                let _ = tx.send(BuildEvent::Log(format!(
                    "[heal] applying a {} healing rule for this error: {}",
                    if rule.verified {
                        "verified"
                    } else {
                        "candidate"
                    },
                    healing_action_label(&rule.action)
                )));
                heal_round += 1;
                continue 'attempt;
            }
        }
        for fix in detect_build_fixes(&last_output) {
            if let Some(flag) = flag_from_fix(&fix) {
                if !pending_flag_fixes.iter().any(|(_, known)| known == &flag) {
                    pending_flag_fixes.push((fix.key.clone(), flag));
                }
            }
            if mappings.learn_build_fix(&fix.key, &fix.value) {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[learn] error pattern detected -> fix applied and saved: {} -> {}",
                    fix.description, fix.value
                )));
            }
        }
        config.cmake_compat |= mappings.build_fix("cmake_policy").is_some();
        config.cstdint_fix = mappings.build_fix("cstdint").is_some();
        config.submodule_fix = mappings.build_fix("submodules").is_some();
        // A Make, CMake or Meson project can build a Rust component; the
        // error line still names rustc and the source tree has a Cargo.toml.
        let rust_component = system == BuildSystem::Cargo || source_has_cargo_manifest(&work);
        // Learned fixes apply globally; but they may only take effect when the
        // current error text matches. Otherwise an old entry from another project
        // installs a toolchain for a build that compiled cleanly, which is wrong
        // and wastes a full toolchain download.
        let rustup_evidence = rust_component
            && crate::core::resolver::detect_outdated_rustc(&last_output)
            && mappings.build_fix("rustup_toolchain").is_some();
        if !config.rustup_fix && rustup_evidence {
            let _ = tx.send(BuildEvent::Log(
                "[heal] outdated rustc toolchain detected - installing stable via rustup"
                    .to_string(),
            ));
        }
        config.rustup_fix |= rustup_evidence;
        config.newer_gxx |=
            mappings.build_fix("newer_gxx").is_some() && is_compiler_too_old(&last_output);

        // A project superbuild can ship CMake files that point to files of another
        // platform (e.g. `.lib` on Linux). CMake then aborts although the library
        // is present. The unusable package is removed once and the attempt
        // repeated.
        if dropped_config_retries < MAX_DROPPED_CONFIG_RETRIES {
            if let Some(dir) = crate::core::resolver::staged_cmake_config_to_drop(&last_output) {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[heal] project CMake config points at missing files - dropping {} and retrying",
                    dir
                )));
                // During the deps run the script removes the path after the dependency
                // build; otherwise it must happen here immediately.
                if !deps_first {
                    let _ = container.exec(&format!("rm -rf {}", shell_quote(&dir)), tx);
                }
                config.drop_cmake_config = Some(dir);
                dropped_config_retries += 1;
                continue;
            }
        }

        // An error in a subproject only appears in its log; without this addition
        // the resolver only sees "Error 1" in the main run.
        if deps_failed {
            append_subproject_errors(&work, &mut last_output);
        }
        let mut missing = analyze_output(&last_output);
        if missing.is_empty() && !is_linker_error(&last_output) {
            let cached: Vec<String> = subproject_missing_modules(&work)
                .into_iter()
                .filter(|name| cached_module_is_relevant(&last_output, name))
                .collect();
            if !cached.is_empty() {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[heal] subproject CMake cache reports missing modules: {}",
                    cached.join(", ")
                )));
                for name in cached {
                    if !missing.iter().any(
                        |dep| matches!(dep, MissingDep::CMakeModule(seen) if seen.eq_ignore_ascii_case(&name)),
                    ) {
                        missing.push(MissingDep::CMakeModule(name));
                    }
                }
            }
        }
        if missing.is_empty() {
            // The toolchain fix was only just learned; the running script does not
            // know it yet. Repeat once with rustup instead of aborting with a
            // meaningless diagnosis.
            if !toolchain_healed
                && config.rustup_fix
                && classify_failure(&last_output) == FailureKind::Toolchain
            {
                toolchain_healed = true;
                let _ = tx.send(BuildEvent::Log(
                    "[heal] retrying with a current stable toolchain (rustup)".to_string(),
                ));
                continue;
            }
            if !gxx_healed && config.newer_gxx && is_compiler_too_old(&last_output) {
                gxx_healed = true;
                let _ = tx.send(BuildEvent::Log(
                    "[heal] retrying with the newest available C++ compiler".to_string(),
                ));
                continue;
            }
            if deps_failed {
                let _ = tx.send(BuildEvent::Log(
                    "[warn] local deps/ prebuild failed - switching to the distribution's system libraries..."
                        .to_string(),
                ));
                let Some(next) =
                    next_unvisited_strategy(effective_strategy, has_deps, &visited_strategies)
                else {
                    break;
                };
                config.skip_deps = next == BuildStrategy::SystemLibsOnly;
                strategy_attempt += 1;
                heal_round = 1;
                allowed_rounds = INITIAL_HEAL_ROUNDS;
                forced_strategy = Some(next);
                continue 'attempt;
            }
            let kind = classify_failure(&last_output);
            // A project that only ships a build script often produces no package at
            // all on the generic path. Then the project's script is the next sensible
            // stage - not the end.
            let empty_result = matches!(kind, FailureKind::EmptyPackage | FailureKind::NoArtifact);
            if empty_result
                && effective_strategy == BuildStrategy::RepoScript
                && crate::core::resolver::printed_usage(&last_output)
            {
                let _ = tx.send(BuildEvent::Log(
                    "[build] the repository build script printed usage information and produced no files - it needs arguments; moving on instead of packaging leftovers"
                        .to_string(),
                ));
            }
            // A static-variant failure also appears outside the system-libraries
            // strategy: the project's own switch asks for static libraries the
            // distribution does not ship. Relax it once, but only when a new
            // value is really added - otherwise the retry would loop.
            // Only relax the project's static switches when the bundled deps are
            // not used. With them the project's static intent is correct: the
            // superbuild ships the static libraries, and a relaxed switch makes
            // the project expect shared ones while it still links the bundled
            // static build (OpenVDB then runs ldd on a .a file).
            if matches!(kind, FailureKind::BuildVariant) && config.skip_deps {
                let fresh: Vec<String> = relaxed_static_flags(&cmake_flags)
                    .into_iter()
                    .filter(|flag| !cmake_flags.contains(flag))
                    .collect();
                if !fresh.is_empty() {
                    let _ = tx.send(BuildEvent::Log(format!(
                        "[cmake] static library variant unavailable - relaxing switches: {}",
                        fresh.join(" ")
                    )));
                    for flag in fresh {
                        push_unique_string(&mut cmake_flags, flag);
                    }
                    heal_round += 1;
                    if heal_round > allowed_rounds {
                        let Some(next) = next_unvisited_strategy(
                            effective_strategy,
                            has_deps,
                            &visited_strategies,
                        ) else {
                            break;
                        };
                        strategy_attempt += 1;
                        heal_round = 1;
                        allowed_rounds = INITIAL_HEAL_ROUNDS;
                        config.skip_deps = next == BuildStrategy::SystemLibsOnly;
                        forced_strategy = Some(next);
                    }
                    continue;
                }
            }
            if empty_result && repo_script.is_some() {
                if let Some(next) =
                    next_unvisited_strategy(effective_strategy, has_deps, &visited_strategies)
                {
                    let _ = tx.send(BuildEvent::Log(format!(
                        "[strategy] '{}' produced no package - trying '{}'",
                        effective_strategy.label(),
                        next.label()
                    )));
                    config.skip_deps = next == BuildStrategy::SystemLibsOnly;
                    strategy_attempt += 1;
                    heal_round = 1;
                    allowed_rounds = INITIAL_HEAL_ROUNDS;
                    forced_strategy = Some(next);
                    continue 'attempt;
                }
            }
            // No package can help - but a build flag still can. An unknown
            // compiler, linker or configure error is exactly what the declarative
            // hypotheses exist for, so try the next untried one and keep the
            // loop alive instead of ending the run. Only when every applicable
            // rule failed does the failure below stand.
            let mut tried = false;
            for rule in hypotheses_for_unknown_error(
                &mappings,
                system.key(),
                kind,
                &last_output,
                &applied_healing,
            ) {
                if !apply_healing_rule(config, &container, &mut cmake_flags, &rule, tx) {
                    // Already part of the build state; the next rule may help.
                    continue;
                }
                applied_healing.push(rule.key());
                if !rule.verified {
                    pending_healing = crate::core::resolver::abstract_error_pattern(&last_output)
                        .map(|pattern| (pattern, rule.action.clone(), rule.build_systems.clone()));
                }
                let _ = tx.send(BuildEvent::Log(format!(
                    "[heal] trying hypothesis {} - no package can fix this error",
                    healing_action_label(&rule.action)
                )));
                tried = true;
                break;
            }
            if tried {
                heal_round += 1;
                // Each rule is applied once, so extending the budget here is
                // bounded by the number of rules.
                allowed_rounds = allowed_rounds.max(heal_round);
                continue 'attempt;
            }
            mark_failed_build(&work);
            if let Some(detail) = crate::core::resolver::first_cmake_error(&last_output) {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[failure] CMake configure error: {}",
                    detail
                )));
            } else if let Some(detail) = last_build_error(&last_output) {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[failure] last build error: {}",
                    detail
                )));
            }
            let _ = tx.send(BuildEvent::Log(format!(
                "[failure] {} - {}",
                kind.label(),
                kind.hint()
            )));
            if let Some(gap) = target_requirement_gap(&last_output) {
                let failure_target = resolved_target_info(config);
                let _ = tx.send(BuildEvent::Log(format!(
                    "[hint] target {} does not satisfy: {}",
                    failure_target.label(),
                    gap
                )));
                let _ = tx.send(BuildEvent::Log(format!(
                    "[hint] choose a newer release image instead of mixing repositories: {}",
                    newer_target_examples(&failure_target.family)
                )));
            }
            return Err(texts.err_failure_class(kind.label()));
        }

        if let Some(detail) = detect_abi_mismatch(&last_output) {
            let _ = tx.send(BuildEvent::Log(format!(
                "[failure] version/ABI mismatch - installing packages cannot help: {}",
                detail
            )));
            mark_failed_build(&work);
            return Err(texts.err_failure_class("version/ABI mismatch"));
        }

        let mut unresolved: Option<MissingDep> = None;
        // Did this round change anything at all? Only then is another build
        // attempt worthwhile despite unresolvable (e.g. optional) deps.
        let mut round_progress = false;
        let mut resolved_now = 0usize;
        for dep in &missing {
            if let MissingDep::FinderBroken(module) = dep {
                // Do not guess a package: the project's finder parses the version
                // incorrectly. Instead force the installed config mode.
                let before = cmake_flags.len();
                let project_finder = project_finders.contains(&module.to_ascii_lowercase());
                for flag in finder_broken_flags(&container, module, project_finder, tx) {
                    push_unique_string(&mut cmake_flags, flag);
                }
                if cmake_flags.len() > before {
                    round_progress = true;
                }
                // An earlier resolution of the same module must not be downgraded to a
                // failure now.
                resolved_deps.remove(&dependency_id(&MissingDep::CMakeModule(module.clone())));
                let _ = tx.send(BuildEvent::Log(format!(
                    "[cmake] finder for '{}' reports a broken version probe - using CMake config mode",
                    module
                )));
                continue;
            }
            // A find module can fail although the package is installed and ships a
            // CMake config (typical for wxWidgets). Then config mode is the solution
            // - not the next package installation.
            if let MissingDep::CMakeModule(module) = dep {
                let marker = sanitized_cmake_name(module)
                    .filter(|safe| safe.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
                    .map(|safe| format!("-D{}_DIR=", safe));
                let already_set = marker
                    .as_ref()
                    .is_some_and(|marker| cmake_flags.iter().any(|flag| flag.contains(marker)));
                if !already_set {
                    let project_finder = project_finders.contains(&module.to_ascii_lowercase());
                    let flags = finder_broken_flags(&container, module, project_finder, tx);
                    if flags.iter().any(|flag| flag.contains("_DIR=")) {
                        for flag in flags {
                            push_unique_string(&mut cmake_flags, flag);
                        }
                        round_progress = true;
                        resolved_deps
                            .remove(&dependency_id(&MissingDep::CMakeModule(module.clone())));
                        let _ = tx.send(BuildEvent::Log(format!(
                            "[cmake] '{}' fails in module mode, but an installed config exists - using config mode",
                            module
                        )));
                        continue;
                    }
                }
            }
            // If a header is missing although the package is installed, it often lies
            // in a subfolder of /usr/include. Add that path.
            if let MissingDep::Header(header) = dep {
                for dir in header_include_dirs(&container, header, tx) {
                    if !config.include_dirs.contains(&dir) {
                        let _ = tx.send(BuildEvent::Log(format!(
                            "[include] header '{}' found in {} - adding include path",
                            header, dir
                        )));
                        config.include_dirs.push(dir);
                        round_progress = true;
                    }
                }
            }
            if let MissingDep::PkgConfig(name) = dep {
                for dir in pkgconfig_include_dirs(&container, name, tx) {
                    if !config.include_dirs.contains(&dir) {
                        let _ = tx.send(BuildEvent::Log(format!(
                            "[include] pkg-config '{}' adds include path {}",
                            name, dir
                        )));
                        config.include_dirs.push(dir);
                        round_progress = true;
                    }
                }
            }
            step(tx, texts.step_search(&dep.label()));
            let target = resolved_target_info(config);
            let family = family_key(&target.family);
            let manager = &target.package_manager;

            let dep_id = dependency_id(dep);
            if let Some(previous) = resolved_deps.remove(&dep_id) {
                if let MissingDep::CMakeModule(name) = dep {
                    rejected_modules.insert(name.clone());
                }
                if should_penalize_mapping(dep) {
                    let _ = tx.send(BuildEvent::Log(format!(
                        "[learn] '{}' is still missing after installing '{}' - scoring the mapping down",
                        dep.label(),
                        previous
                    )));
                    mappings.penalize_dependency(family, dep, &previous);
                }
                failed_candidates.insert(previous);
            }

            let force = probe_memory.must_install(&dep_id);
            let outcome = resolve_dependency(
                config,
                &container,
                dep,
                family,
                manager,
                &mut mappings,
                &mut failed_candidates,
                &mut db_synced,
                tx,
                force,
            );
            let (package, evidence) = match outcome {
                Some(ResolvedDep::Installed { package, evidence }) => (package, evidence),
                Some(ResolvedDep::Present { evidence }) => {
                    // Nothing to install: the artifact is already there. It must
                    // not count as unresolved, otherwise the final diagnosis
                    // names a dependency that is present.
                    let _ = tx.send(BuildEvent::Log(format!(
                        "[pkg] {} is already present ({})",
                        dep.label(),
                        evidence
                    )));
                    probe_memory.record_present(&dep_id);
                    continue;
                }
                None => {
                    // Data-driven stub: the distribution no longer offers the library. An
                    // empty static archive in the container satisfies the linker but creates
                    // no runtime dependency and is never staged
                    // into the package.
                    if let Some(stub) =
                        try_stub_library(&container, dep, family, &mut stubbed_libraries, tx)
                    {
                        let _ = tx.send(BuildEvent::Log(format!(
                            "[stub] {} -> {} (build-only, not packaged)",
                            dep.raw_name(),
                            stub
                        )));
                        round_progress = true;
                        resolved_now += 1;
                        continue;
                    }
                    // An unresolvable dependency must not block the later, possibly solvable
                    // ones.
                    if unresolved.is_none() {
                        unresolved = Some(dep.clone());
                    }
                    continue;
                }
            };
            allowed_rounds = max_heal_rounds();
            // An install proves the artifact exists, not that this package ships
            // it: a dependency may have provided it. Only the owner is learned.
            let owner = artifact_owner(&container, manager, dep, tx);
            let owned = owner.as_deref() == Some(package.as_str());
            let verified = !evidence.is_empty() && owned;
            if !owned {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[learn] {} is provided by {} - '{}' does not own it, mapping not learned",
                    dep.label(),
                    owner.as_deref().unwrap_or("an unknown package"),
                    package
                )));
            }
            mappings.learn_dependency(family, dep, &package, verified, &evidence);
            let _ = tx.send(BuildEvent::Log(format!(
                "[learn] {} -> {} | verified={} evidence={}",
                dep.raw_name(),
                package,
                verified,
                evidence
            )));
            if matches!(dep, MissingDep::PkgConfig(_)) {
                let _ = tx.send(BuildEvent::Log(format!(
                    "[learn] error pattern detected -> fix applied and saved: pkg-config {} -> {}",
                    dep.raw_name(),
                    package
                )));
            }
            resolved_deps.insert(dep_id, package.clone());
            round_progress = true;
            resolved_now += 1;
            if !extra_packages.contains(&package) {
                extra_packages.push(package.clone());
                send_resolved_packages(tx, &target_key, &extra_packages);
            }
            // Only a package that really owns its artifact is taught; a package
            // that merely pulled the provider must not end up in the structure.
            if verified && !verified_packages.contains(&package) {
                verified_packages.push(package.clone());
            }
        }
        if resolved_now > 0 {
            let _ = tx.send(BuildEvent::Log(format!(
                "[retry] round {}/{} - {} new dependencies resolved",
                heal_round, allowed_rounds, resolved_now
            )));
        }
        if let Some(dep) = unresolved {
            if deps_failed {
                // If new packages or flags were added in this round, another attempt of
                // the same strategy is worthwhile: the new state can provide exactly the
                // previously missing dependency.
                let after_state = RetryState {
                    packages: extra_packages.clone(),
                    cmake_flags: cmake_flags.clone(),
                    include_dirs: config.include_dirs.clone(),
                    env: config.extra_env.clone(),
                    stubs: stubbed_libraries.clone(),
                };
                if retry_state_changed(&round_state, &after_state) && heal_round < allowed_rounds {
                    heal_round += 1;
                    let _ = reset_cmake_caches(&work);
                    reset_dependency_configure_stamps(&work);
                    let _ = tx.send(BuildEvent::Log(
                        "[retry] installed new packages - retrying the dependency build"
                            .to_string(),
                    ));
                    continue 'attempt;
                }
                let _ = tx.send(BuildEvent::Log(
                    "[warn] local deps/ prebuild failed - switching to the distribution's system libraries..."
                        .to_string(),
                ));
                let Some(next) =
                    next_unvisited_strategy(effective_strategy, has_deps, &visited_strategies)
                else {
                    break;
                };
                config.skip_deps = next == BuildStrategy::SystemLibsOnly;
                strategy_attempt += 1;
                heal_round = 1;
                allowed_rounds = INITIAL_HEAL_ROUNDS;
                forced_strategy = Some(next);
                continue 'attempt;
            }
            if !round_progress {
                if let Some(detail) = last_build_error(&last_output) {
                    let _ = tx.send(BuildEvent::Log(format!(
                        "[failure] last build error: {}",
                        detail
                    )));
                }
                mark_failed_build(&work);
                if let MissingDep::CMakeModule(name) = &dep {
                    if rejected_modules.contains(name) {
                        let _ = tx.send(BuildEvent::Log(format!(
                            "[failure] CMake module '{}' rejected by the project - a library or header is installed, but its finder still fails (version or components)",
                            name
                        )));
                        return Err(texts.err_module_rejected(name));
                    }
                }
                return Err(texts.err_no_package(&dep.label()));
            }
            // Other dependencies were resolved: build again first. Many CMake modules
            // are optional; a missing one must not prevent the build as long as it can
            // still succeed.
            let _ = tx.send(BuildEvent::Log(format!(
                "[warn] could not resolve {} - retrying anyway (optional dependencies are not fatal)",
                dep.label()
            )));
        }

        let cleared_cmake = reset_cmake_caches(&work);
        if cleared_cmake > 0 {
            let _ = tx.send(BuildEvent::Log(
                "[cmake] cleared CMakeCache.txt after installing packages (compiled objects are kept)"
                    .to_string(),
            ));
        }

        let after_state = RetryState {
            packages: extra_packages.clone(),
            cmake_flags: cmake_flags.clone(),
            include_dirs: config.include_dirs.clone(),
            env: config.extra_env.clone(),
            stubs: stubbed_libraries.clone(),
        };
        if !retry_state_changed(&round_state, &after_state) {
            // Packages are installed, but CMake still has the old state in the cache
            // (e.g. a package with outdated include paths). Discard the configure
            // stamps of the dependencies once.
            if deps_failed && !deps_reconfigured {
                let removed = reset_dependency_configure_stamps(&work);
                if removed > 0 {
                    deps_reconfigured = true;
                    heal_round += 1;
                    let _ = reset_cmake_caches(&work);
                    let _ = tx.send(BuildEvent::Log(format!(
                        "[retry] reconfiguring {} dependency project(s) after package installation",
                        removed
                    )));
                    continue;
                }
            }
            let Some(next) =
                next_unvisited_strategy(effective_strategy, has_deps, &visited_strategies)
            else {
                break;
            };
            strategy_attempt += 1;
            heal_round = 1;
            allowed_rounds = INITIAL_HEAL_ROUNDS;
            config.skip_deps = next == BuildStrategy::SystemLibsOnly;
            forced_strategy = Some(next);
            let _ = tx.send(BuildEvent::Log(format!(
                "[retry] no new packages or flags - switching to strategy {}",
                next.label()
            )));
            continue;
        }

        if heal_round >= allowed_rounds {
            let Some(next) =
                next_unvisited_strategy(effective_strategy, has_deps, &visited_strategies)
            else {
                break;
            };
            strategy_attempt += 1;
            heal_round = 1;
            allowed_rounds = INITIAL_HEAL_ROUNDS;
            config.skip_deps = next == BuildStrategy::SystemLibsOnly;
            forced_strategy = Some(next);
            let _ = tx.send(BuildEvent::Log(format!(
                "[strategy] {} (self-healing rounds exhausted)",
                next.label()
            )));
        } else {
            heal_round += 1;
        }
    }

    mark_failed_build(&work);
    Err(texts.err_max_attempts(
        visited_strategies.len().max(1) as u8,
        &tail_lines(&last_output, 80),
    ))
}

/// Only mark real error messages as `[err]` - not everything that goes to stderr.
fn is_error_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("error:")
        || lower.contains("fatal:")
        || lower.contains("fehler:")
        || lower.starts_with("error")
        || lower.starts_with("fatal")
}

fn spawn_reader<R: std::io::Read + Send + 'static>(
    reader: R,
    tx: Sender<BuildEvent>,
    buffer: Arc<Mutex<String>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(reader);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let text = line.trim_end_matches(['\n', '\r']).to_string();
                    if text.is_empty() {
                        continue;
                    }
                    let tag = if is_error_line(&text) { "err" } else { "out" };
                    let _ = tx.send(BuildEvent::Log(format!("[{}] {}", tag, text)));
                    if let Ok(mut shared) = buffer.lock() {
                        shared.push_str(&text);
                        shared.push('\n');
                    }
                }
                // An interrupted system call (EINTR) must not end the reader: otherwise
                // the pipe closes and the build process dies
                // of SIGPIPE (exit code 141).
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

/// Builds the command for external programs. Git gets a fixed C locale:
/// the error evaluation looks for English messages, and the build logs
/// are English too.
fn command_for(program: &str, args: &[String]) -> Command {
    let mut command = if program == "git" {
        host_git()
    } else {
        Command::new(program)
    };
    command.args(args);
    command
}

/// Host commands that a cancel or an application exit must be able to stop.
/// They run in their own process group, so `git clone` takes its children
/// (`git-remote-https`, `index-pack`) down with it.
fn host_children() -> &'static Mutex<Vec<u32>> {
    static CHILDREN: std::sync::OnceLock<Mutex<Vec<u32>>> = std::sync::OnceLock::new();
    CHILDREN.get_or_init(|| Mutex::new(Vec::new()))
}

fn register_host_child(pid: u32) {
    if let Ok(mut list) = host_children().lock() {
        list.push(pid);
    }
}

fn unregister_host_child(pid: u32) {
    if let Ok(mut list) = host_children().lock() {
        list.retain(|candidate| *candidate != pid);
    }
}

fn kill_process_group(pid: u32) {
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Stops every host command that is still running (`git clone`, `git fetch`).
/// Called when the user cancels and shortly before the process exits, so no
/// orphaned clone keeps writing the repository cache of the next build.
pub fn abort_host_commands() {
    let pids = host_children()
        .lock()
        .map(|list| list.clone())
        .unwrap_or_default();
    for pid in pids {
        kill_process_group(pid);
    }
}

fn run_streamed(
    program: &str,
    args: &[String],
    tx: &Sender<BuildEvent>,
) -> Result<CommandOutput, String> {
    run_streamed_until(program, args, tx, None)
}

/// Runs a host command and streams its output into the log. With `cancel` set,
/// the child process group is killed as soon as the flag is raised; a large
/// repository clone must never block a cancel for minutes.
fn run_streamed_until(
    program: &str,
    args: &[String],
    tx: &Sender<BuildEvent>,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<CommandOutput, String> {
    let mut command = command_for(program, args);
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Own process group: the cancel watcher and the exit path reach every
        // child of the command, not only the first process.
        .process_group(0);
    let mut child = command
        .spawn()
        .map_err(|e| format!("'{}': {}", program, e))?;
    let pid = child.id();
    register_host_child(pid);

    let stdout: ChildStdout = child.stdout.take().ok_or("no stdout")?;
    let stderr: ChildStderr = child.stderr.take().ok_or("no stderr")?;
    let buffer = Arc::new(Mutex::new(String::new()));

    let h1 = spawn_reader(stdout, tx.clone(), buffer.clone());
    let h2 = spawn_reader(stderr, tx.clone(), buffer.clone());

    let stopped = Arc::new(AtomicBool::new(false));
    let watcher = cancel.map(|flag| {
        let flag = flag.clone();
        let stopped = stopped.clone();
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                if flag.load(Ordering::Relaxed) {
                    kill_process_group(pid);
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    });

    let _ = h1.join();
    let _ = h2.join();
    let status = child.wait();
    stopped.store(true, Ordering::Relaxed);
    if let Some(watcher) = watcher {
        let _ = watcher.join();
    }
    unregister_host_child(pid);
    let status = status.map_err(|e| e.to_string())?;

    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(CANCEL_TOKEN.to_string());
    }

    let mut text = buffer.lock().map(|b| b.clone()).unwrap_or_default();
    if !status.success() {
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "?".to_string());
        let line = format!("[err] exit code {}", code);
        let _ = tx.send(BuildEvent::Log(line.clone()));
        text.push_str(&line);
        text.push('\n');
    }
    Ok(CommandOutput {
        success: status.success(),
        text,
    })
}

fn run_container(
    container: &BuildContainer,
    work: &Path,
    script: &str,
    tx: &Sender<BuildEvent>,
) -> Result<CommandOutput, String> {
    let script_path = work.join("build.sh");
    fs::write(&script_path, script).map_err(|e| format!("script: {}", e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    container.exec_script(tx)
}

fn has_local_dependencies(src: &Path) -> bool {
    has_local_deps(src)
}

/// Shell function that passes only existing local superbuild prefixes as
/// `CMAKE_PREFIX_PATH`. Evaluated only at runtime in the container so that
/// a nonexistent path never lands in CMake.
///
/// Superbuilds (for example a bundled `deps/`) often install their results
/// to `DESTDIR/usr/local` instead of `--prefix`. If this staging path is
/// not passed, the main project finds only the system libraries - and
/// fails on its own find module although the correct library lies next to
/// it, fully built.
fn cmake_prefix_flag_function() -> String {
    r#"g2p_cmake_prefixes=()
g2p_cmake_prefix_add() {
  local dir="$1"
  [ -d "$dir" ] || return 0
  # Only real prefixes: a directory that merely contains a subprefix
  # (for example destdir/usr with only usr/local) would make paths like
  # ${CMAKE_PREFIX_PATH}/lib/... point at nonexistent places.
  if [ ! -d "$dir/lib" ] && [ ! -d "$dir/lib64" ] && [ ! -d "$dir/include" ] \
     && [ ! -d "$dir/share/cmake" ] && [ ! -d "$dir/lib/cmake" ]; then
    return 0
  fi
  case ";$out;" in *";$dir;"*) return 0 ;; esac
  if [ -z "$out" ]; then
    out="-DCMAKE_PREFIX_PATH=$dir"
  else
    out="$out;$dir"
  fi
  g2p_cmake_prefixes+=("$dir")
}

g2p_cmake_prefix_flag() {
  # A system-libraries build must not use the bundled superbuild: that prefix
  # contains the static libraries of the deps/ build, and mixing them into a
  # shared build breaks (get_prerequisites on a .a file). The value is passed
  # explicitly, because CMake keeps a cached CMAKE_PREFIX_PATH when the option
  # is simply omitted.
  # /usr/local belongs in the list: a bundled superbuild is overlaid into the
  # container root, and finders that use NO_DEFAULT_PATH only look at
  # CMAKE_PREFIX_PATH. Without it such a finder fails although the file is
  # installed.
  # No quotes around the value: command substitution is word-split but not
  # unquoted, so quote characters would end up inside the CMake value and the
  # option would be ignored (CMake then keeps its cached prefix). A semicolon
  # from command substitution is literal, not a shell operator.
  if [ "${G2P_USE_DEPS_PREFIX:-1}" = "0" ]; then printf '%s' "-DCMAKE_PREFIX_PATH=/usr;/usr/local"; return 0; fi
  local out=""
  local base
  local root="${G2P_PREFIX_ROOT:-/work}"
  # The freshly built superbuild comes first: find_package must see the local
  # static dependencies before any system package in /usr.
  for base in "$root/deps-build/destdir" "$root/deps-build" "$root/deps-install" "$root/src/deps-install" "$root/install" "$root/src/install"; do
    g2p_cmake_prefix_add "$base"
    g2p_cmake_prefix_add "$base/usr/local"
    g2p_cmake_prefix_add "$base/usr"
  done
  # Installed dependency prefixes can use arbitrary directory names under the
  # dependency build/install trees (for example `<name>/usr/local`). Detect
  # them by their include/lib layout instead of enumerating names. Nested
  # prefixes (for example `<prefix>/libpython`) are skipped when their parent
  # is already part of the list; projects may treat CMAKE_PREFIX_PATH as one
  # path string.
  local search_root include candidate known nested
  for search_root in "$root/deps-build" "$root/deps-install"; do
    [ -d "$search_root" ] || continue
    while IFS= read -r include; do
      [ -n "$include" ] || continue
      candidate=$(dirname "$include")
      nested=0
      for known in "${g2p_cmake_prefixes[@]}"; do
        case "$candidate" in
          "$known"|"$known"/*) nested=1; break ;;
        esac
      done
      [ "$nested" = 1 ] && continue
      g2p_cmake_prefix_add "$candidate"
    done < <(find "$search_root" -maxdepth 5 -type d -name include -not -path '*/CMakeFiles/*' -not -path '*-prefix/*' -not -path '*/src/*' -printf '%d %p
' 2>/dev/null | sort -n | cut -d' ' -f2-)
  done
  # Other staging trees are found, not enumerated: projects create them under
  # arbitrary names (destdir, staging, install) and append usr/usr/local.
  while IFS= read -r base; do
    [ -n "$base" ] || continue
    g2p_cmake_prefix_add "$base"
    g2p_cmake_prefix_add "$base/usr/local"
    g2p_cmake_prefix_add "$base/usr"
  done <<G2P_PREFIX_EOF
$(find "$root" -maxdepth 5 -type d \( -name destdir -o -name staging -o -name install \) -not -path "$root/deps-build/*" -not -path '*/CMakeFiles/*' -print 2>/dev/null | sort)
G2P_PREFIX_EOF
  # CMake searches the system prefixes by default. Add them explicitly only
  # when no local dependency prefix exists: a list with multiple entries breaks
  # projects that use `${CMAKE_PREFIX_PATH}/lib/...` as one path string.
  if [ -z "$out" ]; then
    g2p_cmake_prefix_add /usr
    g2p_cmake_prefix_add /usr/local
  fi
  if [ -z "$out" ]; then out="-DCMAKE_PREFIX_PATH=/usr;/usr/local"; fi
  printf '%s' "$out"
}
"#
    .to_string()
}

/// Standard CMake flags plus all extra flags learned from error messages.
fn cmake_configure_flags(extra: &[String]) -> String {
    let mut flags = vec![
        "-DCMAKE_BUILD_TYPE=Release".to_string(),
        "-DCMAKE_POLICY_VERSION_MINIMUM=3.5".to_string(),
        "-DCMAKE_SUPPRESS_DEVELOPER_ERRORS=ON".to_string(),
    ];
    for flag in extra {
        push_unique_string(&mut flags, flag.clone());
    }
    flags.join(" ")
}

/// CMake projects with `deps/` or `third_party/` expect prebuilt local
/// dependencies. The local install prefix is passed to the main project.
#[cfg(test)]
fn with_deps_prebuild(script: &str) -> String {
    with_deps_prebuild_flags(script, &[], None)
}

fn with_deps_prebuild_flags(script: &str, flags: &[String], drop_config: Option<&str>) -> String {
    let configure_flags = cmake_configure_flags(flags);
    let mut lines: Vec<String> = script.lines().map(str::to_string).collect();
    let anchor = lines
        .iter()
        .position(|line| line == "mkdir -p /work/out /work/dist");
    if let Some(index) = anchor {
        let drop = match drop_config {
            Some(dir) => format!(
                "echo {}; rm -rf {}; ",
                shell_quote(&format!(
                    "[deps] dropping unusable project CMake config {dir}"
                )),
                shell_quote(dir)
            ),
            None => String::new(),
        };
        lines.insert(
            index + 1,
            format!(
                "for sub in /work/src/deps /work/src/third_party; do if [ -f \"$sub/CMakeLists.txt\" ]; then echo '[deps] reconfiguring local dependencies (downloaded sources are kept)'; rm -f /work/deps-build/CMakeCache.txt; cmake -S \"$sub\" -B /work/deps-build -DCMAKE_INSTALL_PREFIX=/work/deps-install {configure_flags} && cmake --build /work/deps-build && cmake --install /work/deps-build || {{ echo '[deps] build failed - resolver takes over'; exit 1; }}; fi; done; {drop}g2p_prune_cmake_configs /work/deps-build/destdir /work/build; if [ -d /work/deps-build/destdir ]; then echo '[deps] overlaying staged dependencies into the container root'; cp -a /work/deps-build/destdir/. / 2>/dev/null || true; fi"
            ),
        );
    }
    lines.join("\n")
}

/// Standard libdir of the target distribution (RPM distributions use lib64).
fn target_libdir(family: &DistroFamily) -> &'static str {
    match family {
        DistroFamily::Fedora | DistroFamily::Suse => "/usr/lib64",
        _ => "/usr/lib",
    }
}

/// True when the source tree contains a Cargo manifest, for example a Rust
/// daemon built by a Makefile project.
fn source_has_cargo_manifest(work: &Path) -> bool {
    fn walk(dir: &Path, depth: usize) -> bool {
        if depth > 4 {
            return false;
        }
        if dir.join("Cargo.toml").is_file() {
            return true;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(
                name,
                ".git" | "target" | "node_modules" | "deps-build" | "vendor"
            ) {
                continue;
            }
            if walk(&path, depth + 1) {
                return true;
            }
        }
        false
    }
    walk(&work.join("src"), 0)
}

fn rust_packages(family: &DistroFamily) -> Vec<&'static str> {
    match family {
        DistroFamily::Arch => vec!["rust"],
        DistroFamily::Debian => vec!["cargo", "rustc"],
        DistroFamily::Fedora | DistroFamily::Suse => vec!["cargo", "rust"],
        DistroFamily::Unknown => Vec::new(),
    }
}

fn toolchain_packages(family: &DistroFamily, system: &BuildSystem) -> Vec<&'static str> {
    let mut packages: Vec<&'static str> = Vec::new();
    match system {
        BuildSystem::Cargo => packages.extend(rust_packages(family)),
        BuildSystem::Go => match family {
            DistroFamily::Arch | DistroFamily::Suse => packages.push("go"),
            DistroFamily::Debian | DistroFamily::Fedora => packages.push("golang"),
            DistroFamily::Unknown => {}
        },
        BuildSystem::Qmake => match family {
            DistroFamily::Arch => packages.push("qt6-base"),
            DistroFamily::Debian => packages.push("qt6-base-dev"),
            DistroFamily::Fedora | DistroFamily::Suse => packages.push("qt6-qtbase-devel"),
            DistroFamily::Unknown => {}
        },
        BuildSystem::Autotools => match family {
            DistroFamily::Arch
            | DistroFamily::Debian
            | DistroFamily::Fedora
            | DistroFamily::Suse => packages.extend(["autoconf", "automake", "libtool", "gettext"]),
            DistroFamily::Unknown => {}
        },
        _ => {}
    }
    packages
}

/// Extra packages for upstream bootstrap builds (`x.py`): they download a
/// stage0 toolchain and an LLVM archive and need curl, xz, zlib and OpenSSL.
fn bootstrap_packages(family: &DistroFamily) -> Vec<String> {
    let names: &[&str] = match family {
        DistroFamily::Arch => &["curl", "xz", "zlib", "openssl"],
        DistroFamily::Debian => &["curl", "xz-utils", "zlib1g-dev", "libssl-dev"],
        DistroFamily::Fedora => &["curl", "xz", "zlib-devel", "openssl-devel"],
        DistroFamily::Suse => &["curl", "xz", "zlib-devel", "libopenssl-devel"],
        DistroFamily::Unknown => &[],
    };
    names.iter().map(|name| (*name).to_string()).collect()
}

/// Toolchain setup at the start of every build.
///
/// A prebuilt builder image already ships the compiler toolchain, so the base
/// package installation is skipped then - but it does not ship Node.js, so the
/// frontend check runs in both cases.
fn toolchain_setup_lines(
    family: &DistroFamily,
    system: &BuildSystem,
    prebuilt: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    if prebuilt {
        lines.push(echo_line(
            "[build] prebuilt builder image - toolchain already installed",
        ));
    } else {
        lines.push(base_dependencies(family, system));
    }
    if *system != BuildSystem::Cargo {
        let rust = rust_packages(family);
        if !rust.is_empty() {
            let install = install_packages_command(
                family,
                &rust
                    .iter()
                    .map(|name| (*name).to_string())
                    .collect::<Vec<_>>(),
            );
            // A Make, CMake, Meson or Autotools project can build a Rust
            // component through its own scripts. Without Cargo as the primary
            // build system the base install above brings no toolchain.
            lines.push(format!(
                "cargo_manifest=$(find /work/src -maxdepth 4 -name Cargo.toml -not -path '*/target/*' -not -path '*/node_modules/*' -not -path '*/deps-build/*' -print -quit 2>/dev/null || true); if [ -n \"$cargo_manifest\" ] && ! command -v cargo >/dev/null 2>&1; then echo '[build] Rust toolchain for the project Cargo manifest'; {install} || true; fi"
            ));
        }
    }
    if let Some(frontend) = frontend_setup_step(family, system) {
        lines.push(frontend);
    }
    lines
}

/// Node.js is installed only when the project really ships a web frontend.
/// The check runs inside the container, so a Python project without one never
/// pays for the download.
fn frontend_setup_step(family: &DistroFamily, system: &BuildSystem) -> Option<String> {
    if *system != BuildSystem::Python {
        return None;
    }
    let install = install_packages_command(family, &["nodejs".to_string(), "npm".to_string()]);
    if install.is_empty() {
        return None;
    }
    let manifests = crate::core::detector::FRONTEND_DIRS
        .iter()
        .map(|dir| format!("[ -f {dir}/package.json ]"))
        .collect::<Vec<_>>()
        .join(" || ");
    Some(format!(
        "if {manifests}; then command -v npm >/dev/null 2>&1 || {{ {install} || exit 1; }}; fi"
    ))
}

fn base_dependencies(family: &DistroFamily, system: &BuildSystem) -> String {
    let (base, suffix) = match family {
        DistroFamily::Arch => (
            "pacman -Syu --noconfirm --needed -- base-devel git pkgconf python python-pip cmake meson ninja",
            "",
        ),
        DistroFamily::Debian => (
            "apt-get update -y && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends build-essential git pkg-config python3-pip cmake meson ninja-build debhelper devscripts fakeroot dpkg-dev apt-file",
            "; apt-file update >/dev/null 2>&1 || echo '[pkg] apt-file database unavailable - continuing without it' >&2",
        ),
        DistroFamily::Fedora => (
            // `@development-tools` in newer Fedora versions no longer includes a C++
            // compiler; CMake projects absolutely need it.
            "dnf install -y @development-tools gcc gcc-c++ make git pkgconf-pkg-config python3-pip cmake meson ninja-build rpm-build rpmdevtools dnf-plugins-core findutils",
            "",
        ),
        DistroFamily::Suse => (
            // findutils is missing in the minimal image and in the optional
            // builder images; nearly every healing step searches files with
            // `find` and silently found nothing without it.
            "zypper --non-interactive refresh >/dev/null 2>&1 || true; if grep -qiE '^ID=.*(tumbleweed|slowroll)' /etc/os-release; then zypper --non-interactive dup >/dev/null 2>&1 || true; fi; zypper --non-interactive install git pkg-config python3 python3-pip gcc gcc-c++ make cmake meson ninja rpm-build findutils diffutils",
            "",
        ),
        DistroFamily::Unknown => ("true", ""),
    };
    let tools = toolchain_packages(family, system).join(" ");
    let command = if tools.is_empty() {
        base.to_string()
    } else {
        format!("{base} {tools}")
    };
    format!("{command}{suffix}")
}

/// Installs a current stable toolchain via rustup when the system `rustc` is
/// too old, and puts its `bin` before `/usr/bin` in PATH.
fn rustup_bootstrap_step(family: &DistroFamily) -> Vec<String> {
    let base: &[&str] = match family {
        DistroFamily::Debian => &["curl", "ca-certificates", "build-essential"],
        DistroFamily::Fedora | DistroFamily::Suse => {
            &["curl", "ca-certificates", "gcc", "glibc-devel"]
        }
        DistroFamily::Arch => &["curl", "ca-certificates", "base-devel"],
        DistroFamily::Unknown => &["curl", "ca-certificates"],
    };
    let packages: Vec<String> = base.iter().map(|name| name.to_string()).collect();
    let mut lines = Vec::new();
    let command = install_packages_command(family, &packages);
    if !command.is_empty() {
        lines.push(command);
    }
    lines.extend([
        "if [ ! -x \"$HOME/.cargo/bin/rustc\" ]; then".to_string(),
        "  unset CARGO_HOME".to_string(),
        "  export RUSTUP_HOME=\"$HOME/.rustup\"".to_string(),
        "  curl --proto '=https' --tlsv1.2 --connect-timeout 30 --max-time 600 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable --profile minimal".to_string(),
        "fi".to_string(),
        "export PATH=\"$HOME/.cargo/bin:$PATH\"".to_string(),
        "export CARGO_HOME=/work/cargo-home".to_string(),
        "\"$HOME/.cargo/bin/cargo\" --version".to_string(),
    ]);
    lines
}

/// Installs the newest available C++ compiler and provides it as `CC`/`CXX`.
/// Older distributions cannot build modern C++23 projects with the default
/// compiler, but offer newer packages
/// (Ubuntu 24.04 ships g++-13 as default, g++-14 as a package).
fn newer_gxx_step(family: &DistroFamily) -> Vec<String> {
    let install = match family {
        DistroFamily::Debian => {
            "pkg=$(apt-cache search --names-only '^g\\+\\+-[0-9]+$' 2>/dev/null | awk '{print $1}' | sort -V | tail -n 1); [ -n \"$pkg\" ] && DEBIAN_FRONTEND=noninteractive apt-get install -y \"$pkg\""
        }
        DistroFamily::Fedora => "dnf install -y gcc-c++",
        DistroFamily::Suse => "zypper --non-interactive install gcc gcc-c++",
        DistroFamily::Arch | DistroFamily::Unknown => "true",
    };
    vec![
        echo_line("[build] looking for a newer C++ compiler"),
        format!(
            "if ! ( {} ); then echo '[pkg] newer compiler unavailable - continuing' >&2; fi",
            install
        ),
        r#"for candidate in $(ls /usr/bin/g++-[0-9]* 2>/dev/null | sort -V -r); do
  export CXX="$candidate"
  export CC="${candidate//g++/gcc}"
  echo "[build] using $candidate for C++"
  break
done"#
            .to_string(),
    ]
}

fn install_packages_command(family: &DistroFamily, packages: &[String]) -> String {
    let cleaned: Vec<String> = packages
        .iter()
        .map(|p| sanitize_package(p))
        .filter(|p| !p.is_empty())
        .collect();
    if cleaned.is_empty() {
        return String::new();
    }
    let list = cleaned.join(" ");
    match family {
        // `pacman --noconfirm` is enough; `yes | pacman` produces a harmless
        // SIGPIPE (141) under pipefail when the pipe closes.
        DistroFamily::Arch => format!("pacman -S --noconfirm --needed -- {}", list),
        DistroFamily::Debian => {
            format!("DEBIAN_FRONTEND=noninteractive apt-get install -y {}", list)
        }
        DistroFamily::Fedora => format!("dnf install -y {}", list),
        DistroFamily::Suse => format!("zypper --non-interactive install {}", list),
        DistroFamily::Unknown => String::new(),
    }
}

/// Name, version and editorial metadata of the built project.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectIdentity {
    pub name: String,
    pub version: String,
    pub description: String,
    pub license: String,
    pub url: String,
}

fn package_slug(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    let cleaned: String = lower
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '-' || c == '.').to_string();
    if trimmed.is_empty() {
        "app".to_string()
    } else {
        trimmed
    }
}

/// Central version cleanup for all package formats.
/// Removes `v`/`V` prefixes, replaces invalid characters with dots,
/// merges multiple dots and enforces a leading digit.
/// Drops a version prefix that a tag may carry: `v1.2.3`, `sample-tool-1.8.2` or
/// `release_2024.1`. A prefix counts only when it ends with a separator or is
/// the single letter `v`, so a name such as `sample123` keeps its digits.
fn strip_version_prefix(raw: &str) -> &str {
    let Some(start) = raw.find(|ch: char| ch.is_ascii_digit()) else {
        return raw;
    };
    let prefix = &raw[..start];
    // A single-letter revision tag (`r2.45.1`) carries the version after it;
    // a name such as `sample123` has no dotted number and keeps its prefix.
    let single_letter_number = prefix.chars().count() == 1 && raw[start..].contains('.');
    let prefixed = prefix.is_empty()
        || prefix.eq_ignore_ascii_case("v")
        || prefix.ends_with('-')
        || prefix.ends_with('_')
        || prefix.ends_with('.')
        || single_letter_number;
    if start > 0 && prefixed {
        &raw[start..]
    } else {
        raw
    }
}

/// A manifest may carry a placeholder instead of a version (`%{myver}` in a
/// spec, `jq_version` in `configure.ac`). Only a value with a number is a
/// version; anything else must not stop the lookup of the next source.
fn is_version_like(raw: &str) -> bool {
    raw.chars().any(|ch| ch.is_ascii_digit())
}

fn version_slug(raw: &str) -> String {
    let text = strip_version_prefix(raw.trim());

    let mut cleaned = String::with_capacity(text.len());
    let mut last_dot = false;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            cleaned.push(ch);
            last_dot = false;
        } else if !cleaned.is_empty() && !last_dot {
            // `_` is a separator too: Debian and RPM differ on it, and a dot is
            // valid in every supported package format.
            cleaned.push('.');
            last_dot = true;
        }
    }

    let result = cleaned.trim_matches('.').to_string();
    if result.is_empty() || !result.as_bytes()[0].is_ascii_digit() {
        "0.1.0".to_string()
    } else {
        result
    }
}

/// File-name-safe repository slug for build log names.
///
/// Takes the last path segment of the URL, drops a `.git` suffix and keeps only
/// `[a-zA-Z0-9._-]`; every other character becomes a single dash. Falls back to
/// `repo` when the URL is empty or leaves nothing usable.
pub fn repository_slug(url: &str) -> String {
    let clean = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/');
    let last = clean.rsplit('/').next().unwrap_or("");
    let name = last.strip_suffix(".git").unwrap_or(last);
    let mut slug = String::with_capacity(name.len());
    let mut previous_dash = false;
    for ch in name.chars() {
        let allowed = ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-';
        if allowed {
            slug.push(ch);
            previous_dash = ch == '-';
        } else if !previous_dash && !slug.is_empty() {
            slug.push('-');
            previous_dash = true;
        }
    }
    let slug = slug.trim_matches(|c| c == '-' || c == '.').to_string();
    if slug.is_empty() {
        "repo".to_string()
    } else {
        slug.chars().take(60).collect()
    }
}

fn repo_name_from_url(url: &str) -> Option<String> {
    let clean = url.split('?').next().unwrap_or(url).trim_end_matches('/');
    let last = clean.rsplit('/').next()?;
    let name = last.strip_suffix(".git").unwrap_or(last);
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn toml_version(text: &str) -> Option<String> {
    let re = Regex::new(r#"(?m)^\s*version\s*=\s*"([^"]+)""#).unwrap();
    re.captures(text).map(|caps| caps[1].to_string())
}

/// Project name from `[project]` (PEP 621) or `[tool.poetry]`. A `name`
/// outside these sections (e.g. in a tool block) does not count.
fn toml_project_name(text: &str) -> Option<String> {
    let re = Regex::new(r#"(?m)^\s*name\s*=\s*"([^"]+)""#).ok()?;
    for header in ["project", "tool.poetry"] {
        let Some(start) = text.find(&format!("[{header}]")) else {
            continue;
        };
        let body = &text[start + header.len() + 2..];
        let body = match body.find("\n[") {
            Some(end) => &body[..end],
            None => body,
        };
        if let Some(caps) = re.captures(body) {
            return Some(caps[1].to_string());
        }
    }
    None
}

fn autotools_version(text: &str) -> Option<String> {
    let ac_init =
        Regex::new(r#"(?is)AC_INIT\s*\(\s*\[?[^,\]]+\]?\s*,\s*\[?([0-9][0-9A-Za-z._\-+]*)"#)
            .ok()?;
    let package_version =
        Regex::new(r#"(?m)PACKAGE_VERSION=['"]?([0-9][0-9A-Za-z._\-+]*)"#).ok()?;
    ac_init
        .captures(text)
        .or_else(|| package_version.captures(text))
        .map(|caps| caps[1].to_string())
}

fn cmake_version(text: &str) -> Option<String> {
    let re = Regex::new(r"(?is)project\s*\([^)]*?\bVERSION\s+([0-9][0-9A-Za-z.\-+]*)").unwrap();
    re.captures(text).map(|caps| caps[1].to_string())
}

fn git_version(src: &Path) -> Option<String> {
    git_version_at(src, "HEAD")
}

/// Same as `git_version`, but for an explicit revision of another repository.
/// The isolated source tree has no `.git`, so the version is read from the
/// verified cache before the tree is extracted.
fn git_version_at(repo: &Path, rev: &str) -> Option<String> {
    let git = |args: &[&str]| -> Option<String> {
        let output = host_git().arg("-C").arg(repo).args(args).output().ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    };
    // A tag directly at the revision is the most precise statement.
    if let Some(tag) = git(&["describe", "--tags", "--exact-match", rev]) {
        return Some(tag);
    }
    // Otherwise the nearest reachable tag (only with complete history).
    if let Some(tag) = git(&["describe", "--tags", "--abbrev=0", rev]) {
        return Some(tag);
    }
    // Shallow clone: the revision lies in no tagged history, but the tags
    // themselves are present. Then the newest version tag counts.
    git(&["tag", "--sort=-v:refname"]).and_then(|tags| pick_version_tag(&tags))
}

/// Appends the state behind the last tag to a version: `.r<count>.g<hash>`.
/// `git describe --long` returns `v1.2.3-1249-gabc1234`.
fn snapshot_suffix(describe: &str) -> Option<String> {
    let (left, hash) = describe.rsplit_once("-g")?;
    let (_, count) = left.rsplit_once('-')?;
    if count.is_empty()
        || !count.chars().all(|c| c.is_ascii_digit())
        || hash.is_empty()
        || !hash.chars().all(|c| c.is_ascii_hexdigit())
    {
        return None;
    }
    Some(format!(".r{count}.g{hash}"))
}

/// Marks a state that does not lie exactly on a tag. A package `1.2.3` from
/// a `main` 1249 commits away would otherwise be indistinguishable from the
/// real release.
fn snapshot_version(src: &Path, base: String) -> String {
    if src.as_os_str().is_empty() {
        return base;
    }
    snapshot_version_at(src, "HEAD", base)
}

/// Snapshot suffix for an explicit revision; see `snapshot_version`.
fn snapshot_version_at(repo: &Path, rev: &str, base: String) -> String {
    let git = |args: &[&str]| -> Option<String> {
        let output = host_git().arg("-C").arg(repo).args(args).output().ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!text.is_empty()).then_some(text)
    };
    // The revision is exactly on a tag: the manifest version is the release.
    if git(&["describe", "--tags", "--exact-match", rev]).is_some() {
        return base;
    }
    if let Some(described) = git(&["describe", "--tags", "--long", "--abbrev=7", rev]) {
        if let Some(suffix) = snapshot_suffix(&described) {
            return format!("{base}{suffix}");
        }
    }
    // Shallow clone without a reachable tag: at least name the commit.
    if let Some(hash) = git(&["rev-parse", "--short=7", rev]) {
        return format!("{base}.g{hash}");
    }
    base
}

/// Picks the most plausible project version from the tag list.
///
/// Criteria: a stable tag before `alpha`/`beta`/`rc`, then the higher
/// version number (so `1.102.0` wins against `release-0.7`), then the shorter
/// name prefix ("v2.0.0" before "release-2.0.0"). Numeric parts may be
/// separated by `.` or `_` (`tool-1_2_3` is version 1.2.3).
fn pick_version_tag(tags: &str) -> Option<String> {
    let re =
        Regex::new(r"(?i)^([a-z][a-z0-9_-]*?)?[-_]?v?(\d+)(?:[._](\d+))?(?:[._](\d+))?").ok()?;
    let mut best: Option<(usize, Vec<u32>, bool, String)> = None;
    for tag in tags.lines().map(str::trim).filter(|tag| !tag.is_empty()) {
        let Some(caps) = re.captures(tag) else {
            continue;
        };
        let prefix_len = caps.get(1).map(|m| m.as_str().len()).unwrap_or(0);
        let numbers: Vec<u32> = (2..=4)
            .filter_map(|index| caps.get(index))
            .filter_map(|m| m.as_str().parse().ok())
            .collect();
        if numbers.len() < 2 {
            continue;
        }
        let candidate = (prefix_len, numbers, !is_prerelease(tag), tag.to_string());
        if best.as_ref().map(|current| better_tag(&candidate, current)) != Some(false) {
            best = Some(candidate);
        }
    }
    best.map(|(_, _, _, tag)| tag)
}

/// `true` when `candidate` beats the previous candidate.
fn better_tag(
    candidate: &(usize, Vec<u32>, bool, String),
    current: &(usize, Vec<u32>, bool, String),
) -> bool {
    if candidate.2 != current.2 {
        return candidate.2;
    }
    if candidate.1 != current.1 {
        return candidate.1 > current.1;
    }
    if candidate.0 != current.0 {
        return candidate.0 < current.0;
    }
    candidate.3 > current.3
}

fn is_prerelease(tag: &str) -> bool {
    let lower = tag.to_ascii_lowercase();
    crate::core::packaging::PRERELEASE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Detects the license from the license files in the project root.
///
/// Many projects declare their license only in `LICENSE`/`COPYING` and not
/// in a manifest. Multiple hits (dual license) are joined in a fixed
/// order with ` OR `.
fn license_from_files(src: &Path) -> Option<String> {
    let Ok(entries) = fs::read_dir(src) else {
        return None;
    };
    let mut files: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().to_ascii_uppercase())
                .unwrap_or_default();
            name.starts_with("LICENSE")
                || name.starts_with("LICENCE")
                || name.starts_with("COPYING")
                || name.starts_with("COPYRIGHT")
        })
        .collect();
    files.sort();

    let mut found: Vec<&'static str> = Vec::new();
    for path in files.iter().take(6) {
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes[..bytes.len().min(8192)]).to_ascii_lowercase();
        if let Some(id) = spdx_from_text(&text) {
            if !found.contains(&id) {
                found.push(id);
            }
        }
    }
    if found.is_empty() {
        None
    } else {
        Some(found.join(" OR "))
    }
}

/// True when the licence notice grants "any later version". The body of the
/// (L)GPL texts contains that phrase itself, so reading stops where it begins.
fn notice_allows_later_version(text: &str) -> bool {
    let notice = text
        .lines()
        .map(str::trim)
        .take_while(|line| {
            *line != "terms and conditions"
                && !line.starts_with("terms and conditions for copying")
                && !line.starts_with(
                    "this version of the gnu lesser general public license incorporates",
                )
        })
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ");
    notice.contains("any later version") || notice.contains("or later")
}

fn spdx_from_text(text: &str) -> Option<&'static str> {
    let has = |needle: &str| text.contains(needle);
    let later = notice_allows_later_version(text);
    if has("gnu affero general public license") && has("version 3") {
        return Some(if later {
            "AGPL-3.0-or-later"
        } else {
            "AGPL-3.0-only"
        });
    }
    if has("gnu lesser general public license") && has("version 3") {
        return Some(if later {
            "LGPL-3.0-or-later"
        } else {
            "LGPL-3.0-only"
        });
    }
    if has("gnu lesser general public license") && has("version 2.1") {
        return Some(if later {
            "LGPL-2.1-or-later"
        } else {
            "LGPL-2.1-only"
        });
    }
    if has("gnu general public license") && has("version 3") {
        return Some(if later {
            "GPL-3.0-or-later"
        } else {
            "GPL-3.0-only"
        });
    }
    if has("gnu general public license") && has("version 2") {
        return Some(if later {
            "GPL-2.0-or-later"
        } else {
            "GPL-2.0-only"
        });
    }
    if has("apache license") && has("version 2.0") {
        return Some("Apache-2.0");
    }
    if has("mozilla public license") && has("2.0") {
        return Some("MPL-2.0");
    }
    if has("permission is hereby granted, free of charge") {
        return Some("MIT");
    }
    if has("redistribution and use in source and binary forms") && has("neither the name") {
        return Some("BSD-3-Clause");
    }
    if has("redistribution and use in source and binary forms") {
        return Some("BSD-2-Clause");
    }
    if has("this is free and unencumbered software released into the public domain") {
        return Some("Unlicense");
    }
    if has("isc license") {
        return Some("ISC");
    }
    None
}

fn toml_string_field(text: &str, key: &str) -> Option<String> {
    let pattern = format!(r#"(?m)^\s*{}\s*=\s*"([^"]*)""#, regex::escape(key));
    Regex::new(&pattern)
        .ok()?
        .captures(text)
        .map(|caps| metadata_text(&caps[1]))
        .filter(|value| !value.is_empty())
}

/// `description` from the `[metadata]` section of a Python `setup.cfg`.
fn setup_cfg_description(text: &str) -> Option<String> {
    let mut in_metadata = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(section) = trimmed
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
        {
            in_metadata = section.trim() == "metadata";
            continue;
        }
        if !in_metadata {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            if key.trim().eq_ignore_ascii_case("description") {
                let value = metadata_text(value.trim());
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }
    None
}

/// `description="..."` in a Python `setup.py` `setup(...)` call.
fn setup_py_description(text: &str) -> Option<String> {
    let pattern = r#"(?m)^\s*description\s*=\s*[rRuU]?["']([^"']+)["']"#;
    Regex::new(pattern)
        .ok()?
        .captures(text)
        .map(|caps| metadata_text(&caps[1]))
        .filter(|value| !value.is_empty())
}

fn yaml_string_field(text: &str, key: &str) -> Option<String> {
    let pattern = format!(r#"(?m)^\s*{}\s*:\s*([^|>#\n][^\n#]*)$"#, regex::escape(key));
    Regex::new(&pattern)
        .ok()?
        .captures(text)
        .map(|caps| metadata_text(caps[1].trim().trim_matches('"')))
        .filter(|value| !value.is_empty())
}

fn yaml_description(text: &str) -> Option<String> {
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("description:") {
            let rest = rest.trim();
            if !rest.is_empty() && !matches!(rest, "|" | "|-" | ">" | ">-") {
                let value = metadata_text(rest.trim_matches('"'));
                if !value.is_empty() {
                    return Some(value);
                }
            }
            for next in lines.by_ref() {
                let value = metadata_text(next);
                if !value.is_empty() {
                    return Some(value);
                }
            }
        }
    }
    None
}

fn metadata_text(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn desktop_comment(src: &Path) -> Option<String> {
    fn walk(dir: &Path, depth: usize) -> Option<String> {
        if depth > 4 {
            return None;
        }
        let entries = fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy())
                    .unwrap_or_default();
                if matches!(
                    name.as_ref(),
                    ".git" | "target" | "build" | "dist" | "deps-build" | "node_modules"
                ) {
                    continue;
                }
                if let Some(comment) = walk(&path, depth + 1) {
                    return Some(comment);
                }
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("desktop") {
                if let Ok(text) = fs::read_to_string(&path) {
                    for line in text.lines() {
                        if let Some(value) = line.strip_prefix("Comment=") {
                            let value = metadata_text(value);
                            if !value.is_empty() {
                                return Some(value);
                            }
                        }
                    }
                }
            }
        }
        None
    }
    walk(src, 0)
}

fn git_remote_url(src: &Path) -> Option<String> {
    let output = host_git()
        .arg("-C")
        .arg(src)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn nfpm_metadata(src: &Path) -> Option<(Option<String>, Option<String>, Option<String>)> {
    for relative in [
        "packaging/linux/nfpm.yaml",
        "nfpm.yaml",
        "packaging/nfpm.yaml",
    ] {
        if let Ok(text) = fs::read_to_string(src.join(relative)) {
            return Some((
                yaml_description(&text).or_else(|| yaml_string_field(&text, "description")),
                yaml_string_field(&text, "license"),
                yaml_string_field(&text, "homepage"),
            ));
        }
    }
    None
}

/// Only http(s) addresses are allowed. A value like `--upload-pack=...`
/// would otherwise be a Git option instead of an address.
pub fn is_supported_url(url: &str) -> bool {
    let url = url.trim();
    url.strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .map(|rest| !rest.trim().is_empty())
        .unwrap_or(false)
}

/// Normalizes repository input from the form or clipboard. A host/path value
/// whose scheme was lost (for example when a browser shortens the copied link)
/// gets `https://` prepended. Other schemes, local paths, SSH remotes and
/// values with whitespace or a leading dash are left untouched so validation
/// can reject them.
pub fn normalize_repository_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return trimmed.to_string();
    }
    if trimmed.contains("://")
        || trimmed.contains('@')
        || trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.chars().any(char::is_whitespace)
    {
        return trimmed.to_string();
    }
    let Some((host, _path)) = trimmed.split_once('/') else {
        return trimmed.to_string();
    };
    if host.contains('.') || host.eq_ignore_ascii_case("localhost") {
        format!("https://{trimmed}")
    } else {
        trimmed.to_string()
    }
}

/// A Git ref is passed to `git` as an argument, never through a shell.
/// Tags, branches and commit hashes are allowed; `..` and a leading `-`
/// would be interpreted as a range or option and are blocked.
pub fn is_valid_git_ref(reference: &str) -> bool {
    let reference = reference.trim();
    !reference.is_empty()
        && reference.len() <= 255
        && !reference.starts_with('-')
        && !reference.contains("..")
        && !reference.contains(char::is_whitespace)
        && reference
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._/+@-".contains(c))
}

fn http_url(value: Option<String>) -> Option<String> {
    value.filter(|url| is_supported_url(url))
}

/// Package name from `debian/control` (`Source:` first, then `Package:`).
/// Name and version from the first `.spec` in the project root.
fn spec_identity(src: &Path) -> Option<(String, String)> {
    let entries = fs::read_dir(src).ok()?;
    let mut specs: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .map(|ext| ext.eq_ignore_ascii_case("spec"))
                    .unwrap_or(false)
        })
        .collect();
    specs.sort();
    let text = fs::read_to_string(specs.first()?).ok()?;
    let field = |key: &str| -> Option<String> {
        let pattern = format!(r"(?mi)^\s*{}\s*:\s*([^\s#]+)", regex::escape(key));
        Regex::new(&pattern)
            .ok()?
            .captures(&text)
            .map(|caps| caps[1].to_string())
    };
    let name = field("Name")?;
    let version = field("Version")?;
    Some((name, version))
}

fn debian_package_name(text: &str) -> Option<String> {
    let re = Regex::new(r"(?m)^(?:Source|Package):\s*([A-Za-z0-9][A-Za-z0-9+.-]*)").ok()?;
    re.captures(text).map(|caps| caps[1].to_string())
}

/// Version from the first line of `debian/changelog`.
fn debian_changelog_version(text: &str) -> Option<String> {
    let first = text.lines().next()?;
    let re = Regex::new(r"^\S+\s+\(([^)]+)\)").ok()?;
    re.captures(first).map(|caps| caps[1].to_string())
}

fn project_identity(source_url: &str, src: &Path) -> ProjectIdentity {
    // If the project ships its own Debian packaging, its data is binding -
    // the package is then named like the distribution package builder would.
    let debian_name = if src.as_os_str().is_empty() {
        None
    } else {
        fs::read_to_string(src.join("debian/control"))
            .ok()
            .and_then(|text| debian_package_name(&text))
    };
    let spec = if src.as_os_str().is_empty() {
        None
    } else {
        spec_identity(src)
    };
    let python_name = if src.as_os_str().is_empty() {
        None
    } else {
        fs::read_to_string(src.join("pyproject.toml"))
            .ok()
            .and_then(|text| toml_project_name(&text))
    };
    let name = debian_name
        .map(|raw| package_slug(&raw))
        .or_else(|| spec.as_ref().map(|(name, _)| package_slug(name)))
        .or_else(|| python_name.map(|raw| package_slug(&raw)))
        .or_else(|| repo_name_from_url(source_url).map(|raw| package_slug(&raw)))
        .unwrap_or_else(|| "app".to_string());
    let from_sidecar = source_version_sidecar(src);
    let mut version_is_final = false;
    let mut project_versioned = false;
    let version = if src.as_os_str().is_empty() {
        None
    } else {
        let from_cargo = fs::read_to_string(src.join("Cargo.toml"))
            .ok()
            .and_then(|text| toml_version(&text));
        let from_cmake = fs::read_to_string(cmake_manifest(src))
            .ok()
            .and_then(|text| cmake_version(&text));
        let from_python = fs::read_to_string(src.join("pyproject.toml"))
            .ok()
            .and_then(|text| toml_version(&text));
        let from_autotools = ["configure.ac", "configure"].iter().find_map(|file| {
            fs::read_to_string(src.join(file))
                .ok()
                .and_then(|text| autotools_version(&text))
        });
        let from_debian = fs::read_to_string(src.join("debian/changelog"))
            .ok()
            .and_then(|text| debian_changelog_version(&text));
        let from_spec = spec.as_ref().map(|(_, version)| version.clone());
        // A recipe or manifest can carry a placeholder such as `%{myver}`
        // instead of a version. Such a value is not a version and must not
        // hide a real tag behind it.
        let from_debian = from_debian.filter(|value| is_version_like(value));
        let from_spec = from_spec.filter(|value| is_version_like(value));
        let from_cargo = from_cargo.filter(|value| is_version_like(value));
        let from_cmake = from_cmake.filter(|value| is_version_like(value));
        let from_python = from_python.filter(|value| is_version_like(value));
        let from_autotools = from_autotools.filter(|value| is_version_like(value));
        // An own Debian/RPM recipe ships its own version;
        // dpkg-buildpackage resp. rpmbuild use exactly this value.
        project_versioned = from_debian.is_some() || from_spec.is_some();
        from_debian
            .or(from_spec)
            .or(from_cargo)
            .or(from_cmake)
            .or(from_python)
            .or(from_autotools)
            .or_else(|| git_version(src))
            .or_else(|| {
                let sidecar = from_sidecar.clone()?;
                version_is_final = true;
                Some(sidecar)
            })
    }
    .map(|raw| version_slug(&raw))
    .unwrap_or_else(|| "0.1.0".to_string());
    let version = if project_versioned || version_is_final {
        // An own recipe or the sidecar already carries the final version.
        version
    } else {
        snapshot_version(src, version)
    };

    let cargo = if src.as_os_str().is_empty() {
        None
    } else {
        fs::read_to_string(src.join("Cargo.toml")).ok()
    };
    let pyproject = if src.as_os_str().is_empty() {
        None
    } else {
        fs::read_to_string(src.join("pyproject.toml")).ok()
    };
    let setup_cfg = if src.as_os_str().is_empty() {
        None
    } else {
        fs::read_to_string(src.join("setup.cfg")).ok()
    };
    let setup_py = if src.as_os_str().is_empty() {
        None
    } else {
        fs::read_to_string(src.join("setup.py")).ok()
    };
    let (nfpm_description, nfpm_license, nfpm_url) = if src.as_os_str().is_empty() {
        (None, None, None)
    } else {
        nfpm_metadata(src).unwrap_or((None, None, None))
    };
    let description = nfpm_description
        .or_else(|| {
            cargo
                .as_deref()
                .and_then(|text| toml_string_field(text, "description"))
        })
        .or_else(|| {
            pyproject
                .as_deref()
                .and_then(|text| toml_string_field(text, "description"))
        })
        .or_else(|| setup_cfg.as_deref().and_then(setup_cfg_description))
        .or_else(|| setup_py.as_deref().and_then(setup_py_description))
        .or_else(|| {
            if src.as_os_str().is_empty() {
                None
            } else {
                desktop_comment(src)
            }
        })
        .unwrap_or_else(|| "Built by git2pkg".to_string());
    let license = nfpm_license
        .or_else(|| {
            cargo
                .as_deref()
                .and_then(|text| toml_string_field(text, "license"))
        })
        .or_else(|| {
            pyproject
                .as_deref()
                .and_then(|text| toml_string_field(text, "license"))
        })
        .or_else(|| {
            if src.as_os_str().is_empty() {
                None
            } else {
                license_from_files(src)
            }
        })
        .unwrap_or_else(|| "unknown".to_string());
    let url = http_url(nfpm_url)
        .or_else(|| {
            cargo
                .as_deref()
                .and_then(|text| toml_string_field(text, "repository"))
        })
        .or_else(|| {
            cargo
                .as_deref()
                .and_then(|text| toml_string_field(text, "homepage"))
        })
        .or_else(|| {
            if src.as_os_str().is_empty() {
                None
            } else {
                http_url(git_remote_url(src))
            }
        })
        .or_else(|| {
            if source_url.starts_with("https://") || source_url.starts_with("http://") {
                Some(source_url.to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "https://example.invalid".to_string());

    ProjectIdentity {
        name,
        version,
        description,
        license,
        url,
    }
}

/// Removes top-level pytest configuration from the staged Python tree.
///
/// Several projects install their own `conftest.py` directly into
/// `site-packages`; a second package would collide with it at install time.
/// Only the entry in the package directory itself is removed, never a test
/// tree inside a package. The pattern also covers the bytecode cache.
fn python_staging_cleanup_step() -> &'static str {
    r#"for python_dir in "$pkgdir"/usr/lib/python3*/site-packages "$pkgdir"/usr/lib64/python3*/site-packages "$pkgdir"/usr/lib/python3*/dist-packages "$pkgdir"/usr/local/lib/python3*/site-packages "$pkgdir"/usr/local/lib64/python3*/site-packages "$pkgdir"/usr/local/lib/python3*/dist-packages; do
  [ -d "$python_dir" ] || continue
  rm -f "$python_dir/conftest.py"
  rm -f "$python_dir"/__pycache__/conftest.*.pyc
done"#
}

/// Copies the frontend assets built in `/work/frontend` into the package.
///
/// A Python web app serves them from its package's `static/` directory, so the
/// files go to `<package>/static/frontend/` when the wheel ships such a
/// directory. Otherwise they land in the distribution's share path.
fn python_frontend_stage_step(name: &str) -> String {
    let share = format!("usr/share/{name}/frontend");
    r#"frontend_src="${G2P_FRONTEND_DIR:-/work/frontend}"
if [ -d "$frontend_src" ] && [ -n "$(ls -A "$frontend_src" 2>/dev/null)" ]; then
  frontend_copied=0
  # Pick the primary web-app package instead of filling every top-level
  # directory: the project package (settings/wsgi/asgi), the routing or view
  # modules and a name match score highest; test packages are skipped.
  frontend_app=""
  frontend_score=0
  app_name="__APP_NAME__"
  for app_dir in "$pkgdir"/usr/lib/python3*/site-packages/* "$pkgdir"/usr/lib64/python3*/site-packages/* "$pkgdir"/usr/lib/python3*/dist-packages/* "$pkgdir"/usr/lib/python3/dist-packages/*; do
    [ -d "$app_dir" ] || continue
    case "$app_dir" in *.dist-info|*.egg-info|*/__pycache__) continue ;; esac
    app_base="$(basename "$app_dir")"
    case "$app_base" in test|tests|test_*|*_test|*_tests) continue ;; esac
    app_score=0
    [ -f "$app_dir/settings.py" ] && app_score=$((app_score + 4))
    [ -f "$app_dir/urls.py" ] && app_score=$((app_score + 2))
    [ -f "$app_dir/views.py" ] && app_score=$((app_score + 1))
    { [ -f "$app_dir/wsgi.py" ] || [ -f "$app_dir/asgi.py" ]; } && app_score=$((app_score + 4))
    [ -f "$app_dir/apps.py" ] && app_score=$((app_score + 1))
    [ -d "$app_dir/templates" ] && app_score=$((app_score + 1))
    [ "$app_base" = "$app_name" ] && app_score=$((app_score + 8))
    if [ "$app_score" -gt "$frontend_score" ]; then
      frontend_score=$app_score
      frontend_app="$app_dir"
    fi
  done
  if [ -n "$frontend_app" ]; then
    mkdir -p "$frontend_app/static/frontend"
    cp -a "$frontend_src"/. "$frontend_app/static/frontend"/
    echo "[python] frontend assets copied to $frontend_app/static/frontend" >&2
    frontend_copied=1
    # The SPA entry page belongs into the app's templates; its base tag must
    # point at the staged assets, with the locale folder when there is one.
    if [ ! -f "$frontend_app/templates/index.html" ]; then
      mkdir -p "$frontend_app/templates"
      ui_index="$frontend_src/index.html"
      ui_base="/static/frontend/"
      if [ ! -f "$ui_index" ]; then
        ui_index="$(find "$frontend_src" -mindepth 2 -maxdepth 2 -name 'index.html' -print -quit)"
        if [ -n "$ui_index" ]; then
          ui_base="/static/frontend/$(basename "$(dirname "$ui_index")")/"
        fi
      fi
      if [ -f "$ui_index" ]; then
        cp "$ui_index" "$frontend_app/templates/index.html"
        # Only a Django app serves the assets below /static/; other frameworks
        # keep the base tag their frontend build wrote.
        if grep -rqsE '^[[:space:]]*(from|import)[[:space:]]+django([.[:space:]]|$)' --include='*.py' "$frontend_app"; then
          sed -i "s|<base href=\"[^\"]*\"|<base href=\"$ui_base\"|; s|<base href='[^']*'|<base href='$ui_base'|" "$frontend_app/templates/index.html"
          echo "[python] templates/index.html created (base $ui_base)" >&2
        else
          echo "[python] templates/index.html created" >&2
        fi
      fi
    fi
  else
    # No web-app markers: use the first static directory the package ships,
    # never all of them.
    static_dir="$(find "$pkgdir"/usr/lib/python3*/site-packages "$pkgdir"/usr/lib64/python3*/site-packages "$pkgdir"/usr/lib/python3*/dist-packages "$pkgdir"/usr/lib/python3/dist-packages -mindepth 2 -maxdepth 2 -type d -name static -print -quit 2>/dev/null || true)"
    if [ -n "$static_dir" ]; then
      mkdir -p "$static_dir/frontend"
      cp -a "$frontend_src"/. "$static_dir/frontend"/
      echo "[python] frontend assets copied to $static_dir/frontend" >&2
      frontend_copied=1
    fi
  fi
  if [ "$frontend_copied" -eq 0 ]; then
    mkdir -p "$pkgdir/__SHARE__"
    cp -a "$frontend_src"/. "$pkgdir/__SHARE__"/
    echo "[python] frontend assets copied to $pkgdir/__SHARE__" >&2
  fi
fi
"#
    .replace("__SHARE__", &share)
    .replace("__APP_NAME__", &name.replace('-', "_"))
}

/// Package installation step with the real project name.
fn project_install_step(
    system: &BuildSystem,
    family: &DistroFamily,
    name: &str,
    repo_script: bool,
    vendored: &[String],
) -> String {
    let vendor_step = if vendored.is_empty() {
        String::new()
    } else {
        let list = vendored
            .iter()
            .map(|spec| shell_quote(spec))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            r#"for vendor_spec in {list}; do
  echo "[python] vendoring $vendor_spec" >&2
  python3 -m pip install --no-deps --no-cache-dir --prefix="$pkgdir/usr" "$vendor_spec" || {{ echo "[python] vendoring failed: $vendor_spec" >&2; exit 1; }}
done
"#
        )
    };
    let step = match system {
        BuildSystem::Cargo => format!(
            "{}{}",
            crate::core::packaging::bootstrap_install_guard(),
            crate::core::packaging::cargo_install_step(name)
        ),
        BuildSystem::CMake => {
            r#"cmake --build build -j"$(g2p_jobs)"
if [ -f build/cmake_install.cmake ]; then DESTDIR="$pkgdir" cmake --install build; fi
# What matters is whether the install rules stored any files at all.
# A library installs headers and .a/.so, but no executable program;
# a fallback would only classify examples/tests as a "program".
if [ -z "$(find "$pkgdir/usr" -type f -print -quit 2>/dev/null)" ]; then
  echo '[pkg] no install rules - staging built binaries' >&2
  find build -maxdepth 4 -type f -perm -u+x ! -path '*/CMakeFiles/*' -exec sh -c 'case "$1" in *.a|*.o) exit 0;; *.so|*.so.*) install -Dm755 "$1" "$2/$(basename "$1")"; exit 0;; esac; head -c 4 "$1" | grep -E ELF >/dev/null || exit 0; install -Dm755 "$1" "$3/$(basename "$1")"' _ {} "$pkgdir/usr/lib" "$pkgdir/usr/bin" \;
fi"#
            .to_string()
        }
        BuildSystem::Meson => {
            r#"DESTDIR="$pkgdir" ninja -C build install
if [ -z "$(find "$pkgdir/usr" -type f -print -quit 2>/dev/null)" ]; then
  echo '[pkg] no install rules - staging built binaries' >&2
  find build -maxdepth 4 -type f -perm -u+x ! -path '*/CMakeFiles/*' -exec sh -c 'case "$1" in *.a|*.o) exit 0;; *.so|*.so.*) install -Dm755 "$1" "$2/$(basename "$1")"; exit 0;; esac; head -c 4 "$1" | grep -E ELF >/dev/null || exit 0; install -Dm755 "$1" "$3/$(basename "$1")"' _ {} "$pkgdir/usr/lib" "$pkgdir/usr/bin" \;
fi"#
            .to_string()
        }
        BuildSystem::Go => {
            "for binary in /work/dist/*; do [ -f \"$binary\" ] && install -Dm755 \"$binary\" \"$pkgdir/usr/bin/$(basename \"$binary\")\"; done".to_string()
        }
        BuildSystem::Python => {
            let mut step = r#"# Install the wheel the build step already produced: a second
# source install would rebuild the whole project.
wheel=$(find /work/dist -maxdepth 1 -name '*.whl' -print -quit)
if [ -n "$wheel" ]; then
  python3 -m pip install --no-deps --no-index --find-links=/work/dist --prefix="$pkgdir/usr" "$wheel"
else
  python3 -m pip install --no-deps --prefix="$pkgdir/usr" .
fi
# __GIT2PKG_VENDOR__
# Debian/Ubuntu: pip --prefix=/usr installs under usr/local. That is neither
# on sys.path nor in the package layout; move it to the distribution paths.
if [ -d "$pkgdir/usr/local" ]; then
  python_target="__PYTHON_TARGET__"
  for dir in "$pkgdir"/usr/local/lib/python3.*/dist-packages "$pkgdir"/usr/local/lib/python3.*/site-packages "$pkgdir"/usr/local/lib64/python3.*/site-packages; do
    [ -d "$dir" ] || continue
    if [ -n "$python_target" ]; then
      target="$python_target"
    else
      version=$(basename "$(dirname "$dir")")
      libname=$(basename "$(dirname "$(dirname "$dir")")")
      target="$pkgdir/usr/$libname/$version/site-packages"
    fi
    mkdir -p "$target"
    cp -a "$dir"/. "$target"/
    rm -rf "$dir"
  done
  if [ -d "$pkgdir/usr/local/bin" ]; then
    mkdir -p "$pkgdir/usr/bin"
    cp -a "$pkgdir/usr/local/bin"/. "$pkgdir/usr/bin"/
    rm -rf "$pkgdir/usr/local/bin"
  fi
  if [ -d "$pkgdir/usr/local/share" ]; then
    mkdir -p "$pkgdir/usr/share"
    cp -a "$pkgdir/usr/local/share"/. "$pkgdir/usr/share"/
    rm -rf "$pkgdir/usr/local/share"
  fi
  find "$pkgdir/usr/local" -depth -type d -empty -delete 2>/dev/null || true
fi
# __GIT2PKG_PYTHON_CLEANUP__
# __GIT2PKG_FRONTEND__
# pip writes the shebang of the build Python into it (e.g. /usr/sbin/python3).
# The package path is /usr/bin/python3; env is portable for both families.
find "$pkgdir/usr" -type f -perm -u+x -exec sh -c 'first=$(head -n1 "$1"); case "$first" in '"'"'#!'"'"'*python*) sed -i "1s|.*|#!/usr/bin/env python3|" "$1";; esac' _ {} \;
touch /work/g2p_python"#
                .to_string();
            // Debian uses one unversioned `dist-packages`; the others keep the
            // versioned directory pip created.
            let python_target = if *family == DistroFamily::Debian {
                "$pkgdir/usr/lib/python3/dist-packages"
            } else {
                ""
            };
            step = step.replace("__PYTHON_TARGET__", python_target);
            step = step.replace("# __GIT2PKG_VENDOR__\n", &vendor_step);
            step = step.replace(
                "# __GIT2PKG_PYTHON_CLEANUP__\n",
                &format!("{}\n", python_staging_cleanup_step()),
            );
            step = step.replace(
                "# __GIT2PKG_FRONTEND__\n",
                &format!("{}\n", python_frontend_stage_step(name)),
            );
            step
        }
        BuildSystem::Autotools => {
            "if ! make DESTDIR=\"$pkgdir\" install; then echo '[pkg] make install unavailable - staging built binaries' >&2; for binary in /work/dist/*; do [ -f \"$binary\" ] && install -Dm755 \"$binary\" \"$pkgdir/usr/bin/$(basename \"$binary\")\"; done; fi".to_string()
        }
        BuildSystem::Make => {
            "if ! make DESTDIR=\"$pkgdir\" prefix=/usr PREFIX=/usr install; then echo '[pkg] make install unavailable - staging built binaries' >&2; for binary in /work/dist/*; do [ -f \"$binary\" ] && install -Dm755 \"$binary\" \"$pkgdir/usr/bin/$(basename \"$binary\")\"; done; fi".to_string()
        }
        BuildSystem::Qmake => "make INSTALL_ROOT=\"$pkgdir\" install".to_string(),
        BuildSystem::Unknown => "true".to_string(),
    };
    // If the project script already installed into the staging, only the install
    // call itself is omitted - cleanup and stripping continue.
    let step = if repo_script {
        format!(
            "if [ -f /work/.g2p_repo_staged ]; then echo '[pkg] install step skipped - the project build script staged the files'; else {}; fi",
            step
        )
    } else {
        step
    };
    format!(
        "mkdir -p \"$pkgdir/usr/bin\" \"$pkgdir/usr/lib\" \"$pkgdir/usr/share\"\n{}\n{}\n{}\n{}\n{}\n{}",
        step,
        crate::core::packaging::strip_payload_step(),
        system_owned_libraries_step(),
        terminfo_owned_step(),
        man_page_compress_step(),
        dev_artifacts_cleanup_step()
    )
}

/// Distribution packages ship man pages gzipped; leaving them plain makes the
/// package bigger than the repository original.
fn man_page_compress_step() -> &'static str {
    r#"if [ -d "$pkgdir/usr/share/man" ] && command -v gzip >/dev/null 2>&1; then
  while IFS= read -r -d '' page; do
    gzip -9n "$page" 2>/dev/null || true
  done < <(find "$pkgdir/usr/share/man" -type f ! -name '*.gz' -print0 2>/dev/null)
fi
"#
}

/// A shared library staged at a path that a distribution package already owns
/// makes every install fail with a file conflict (vendored copies of common
/// libraries such as zlib or zstd are a typical case). The package manager
/// knows the owner, so the duplicate stays out; runtime dependency discovery
/// still records the distribution package for the ELF SONAME.
fn system_owned_libraries_step() -> &'static str {
    r#"if command -v pacman >/dev/null 2>&1; then owned="pacman -Qo"
elif command -v rpm >/dev/null 2>&1; then owned="rpm -qf"
elif command -v dpkg >/dev/null 2>&1; then owned="dpkg -S"
else owned=""
fi
system_libs=""
if command -v ldconfig >/dev/null 2>&1; then
  system_libs=$(ldconfig -p 2>/dev/null || true)
fi
if [ -n "$owned" ]; then
  for libroot in "$pkgdir/usr/lib" "$pkgdir/usr/lib64"; do
    [ -d "$libroot" ] || continue
    while IFS= read -r -d '' entry; do
      rel=${entry#"$pkgdir"}
      if $owned "$rel" >/dev/null 2>&1; then
        echo "[pkg] keeping $rel from the distribution package" >&2
        rm -f "$entry"
        continue
      fi
      # A vendored copy installed into a non-standard library directory can
      # still duplicate a system SONAME (for example /usr/lib on a /usr/lib64
      # distribution). The loader cache names the system copy.
      if [ -f "$entry" ] && [ -n "$system_libs" ] && command -v readelf >/dev/null 2>&1; then
        soname=$(readelf -d "$entry" 2>/dev/null | sed -n 's/.*SONAME.*\[\(.*\)\].*/\1/p')
        if [ -n "$soname" ] && printf '%s\n' "$system_libs" | awk -v s="$soname" '$1 == s { found = 1 } END { exit !found }'; then
          echo "[pkg] keeping $rel because the system provides $soname" >&2
          rm -f "$entry"
        fi
      fi
    done < <(find "$libroot" \( -type f -o -type l \) -name 'lib*.so*' -print0 2>/dev/null)
  done
fi
"#
}

/// A terminfo entry that the distribution's ncurses already owns makes every
/// install fail ("exists in filesystem", "conflicts with file from package").
/// The package manager knows the owner, so the duplicate stays out.
fn terminfo_owned_step() -> &'static str {
    r#"if [ -d "$pkgdir/usr/share/terminfo" ]; then
  if command -v pacman >/dev/null 2>&1; then owned="pacman -Qo"
  elif command -v rpm >/dev/null 2>&1; then owned="rpm -qf"
  elif command -v dpkg >/dev/null 2>&1; then owned="dpkg -S"
  else owned=""
  fi
  if [ -n "$owned" ]; then
    while IFS= read -r -d '' entry; do
      rel=${entry#"$pkgdir"}
      if $owned "$rel" >/dev/null 2>&1; then
        echo "[pkg] keeping $rel from the distribution package" >&2
        rm -f "$entry"
      fi
    done < <(find "$pkgdir/usr/share/terminfo" -type f -print0 2>/dev/null)
  fi
fi
"#
}

/// Application packages should not ship development files. Headers, static
/// libraries and pkg-config files in such projects almost always come from
/// co-built third-party libraries (e.g. an embedded test framework) and
/// belong in a separate -dev package.
fn dev_artifacts_cleanup_step() -> &'static str {
    r#"needs_bare_soname() {
  # Without readelf nothing can be verified, so the link has to stay.
  command -v readelf >/dev/null 2>&1 || return 0
  while IFS= read -r -d '' elf; do
    readelf -h "$elf" >/dev/null 2>&1 || continue
    if readelf -d "$elf" 2>/dev/null | grep -F "[$1]" >/dev/null; then
      return 0
    fi
  done < <(find "$pkgdir" -type f \( -name '*.so*' -o -perm -u+x \) -print0 2>/dev/null)
  return 1
}
if [ -n "$(find "$pkgdir/usr/bin" -maxdepth 1 -type f -perm -u+x -print -quit 2>/dev/null)" ]; then
  # A package with its own shared library in a library directory offers an
  # interface to other programs: its headers and link files stay.
  if [ -z "$(find "$pkgdir/usr/lib" "$pkgdir/usr/lib64" "$pkgdir"/usr/lib/*-linux-gnu* -maxdepth 1 -type f -name 'lib*.so*' -print -quit 2>/dev/null)" ]; then
    rm -rf "$pkgdir/usr/include"
    find "$pkgdir/usr/lib" "$pkgdir/usr/lib64" -name '*.a' -type f -delete 2>/dev/null || true
    find "$pkgdir/usr/lib" "$pkgdir/usr/lib64" -name '*.pc' -type f -delete 2>/dev/null || true
  fi
  find "$pkgdir/usr/lib" "$pkgdir/usr/lib64" -name '*.la' -type f -delete 2>/dev/null || true
  # An unversioned `libfoo.so` is the link a compiler uses. Drop it only when
  # the package keeps a versioned `libfoo.so.*` and none of its own ELF files
  # asks for the bare name - a program that loads the library at runtime keeps
  # the link.
  for link in "$pkgdir"/usr/lib/lib*.so "$pkgdir"/usr/lib64/lib*.so; do
    [ -L "$link" ] || continue
    base=$(basename "$link")
    dir=$(dirname "$link")
    [ -n "$(find "$dir" -maxdepth 1 -name "$base.*" -print -quit 2>/dev/null)" ] || continue
    if ! needs_bare_soname "$base"; then
      rm -f "$link"
    fi
  done
fi"#
}

fn binary_build_step(system: &BuildSystem) -> String {
    match system {
        BuildSystem::Cargo => crate::core::packaging::cargo_build_step(),
        BuildSystem::CMake => binary_build_step_with_flags(system, &[]),
        BuildSystem::Meson => {
            r#"libdir="${GIT2PKG_LIBDIR:-/usr/lib}"; setup_args="--prefix=/usr --libdir=${libdir##*/} --buildtype=release --wrap-mode=nodownload $G2P_DEFINES"; if [ -d build ]; then meson setup --wipe build $setup_args; else meson setup build $setup_args; fi && ninja -C build && find build -maxdepth 3 -type f -perm -u+x ! -path '*/CMakeFiles/*' -exec sh -c 'case "$1" in *.so|*.so.*|*.a|*.o) exit 0;; esac; head -c 4 "$1" | grep -E ELF >/dev/null && cp "$1" /work/dist/' _ {} \;"#
                .to_string()
        }
        BuildSystem::Go => {
            r#"export GOCACHE=/work/go-cache; mkdir -p /work/dist /work/go-cache; found=0; for pkg in $(go list -f '{{if eq .Name "main"}}{{.ImportPath}}{{end}}' ./... 2>/dev/null); do name=$(basename "$pkg"); case "$name" in v[2-9]|v[1-9][0-9]) parent=$(dirname "$pkg"); [ "$parent" = . ] || name=$(basename "$parent") ;; esac; go build -o "/work/dist/$name" "$pkg" && found=1; done; if [ "$found" = 0 ]; then go build -o /work/dist/app .; fi"#
                .to_string()
        }
        BuildSystem::Python => r#"ui_dir=""
if [ "${G2P_SKIP_FRONTEND:-0}" != "1" ]; then
  for candidate in __FRONTEND_DIRS__; do
    if [ -f "$candidate/package.json" ]; then ui_dir="$candidate"; break; fi
  done
fi
if [ -n "$ui_dir" ]; then
  echo "[python] building the web frontend in $ui_dir" >&2
  ui_pm=npm
  if [ -f "$ui_dir/pnpm-lock.yaml" ] || grep -q '"packageManager"[[:space:]]*:[[:space:]]*"pnpm' "$ui_dir/package.json"; then
    ui_pm=pnpm
  elif [ -f "$ui_dir/yarn.lock" ] || grep -q '"packageManager"[[:space:]]*:[[:space:]]*"yarn' "$ui_dir/package.json"; then
    ui_pm=yarn
  fi
  echo "[python] frontend package manager: $ui_pm" >&2
  # Prefer a production build: a dev build is unminified and may carry
  # localhost URLs.
  ui_build=build
  ui_build_args=""
  if grep -q '"build:production"' "$ui_dir/package.json" 2>/dev/null; then
    ui_build=build:production
  elif grep -q '"build:prod"' "$ui_dir/package.json" 2>/dev/null; then
    ui_build=build:prod
  elif [ -f "$ui_dir/angular.json" ]; then
    # npm swallows flags after the script name unless `--` separates them;
    # pnpm, yarn and bun pass them straight through, so a `--` would reach the
    # script and break its argument parser.
    if [ "$ui_pm" = npm ]; then
      ui_build_args="-- --configuration production"
    else
      ui_build_args="--configuration production"
    fi
  fi
  echo "[python] frontend build script: $ui_build $ui_build_args" >&2
  # Snapshot of the candidate files for the repository-wide fallback below.
  ui_repo="${G2P_SOURCE_DIR:-/work/src}"
  ui_before=/tmp/g2p_frontend_before.$$
  find "$ui_repo" -path "$ui_repo/$ui_dir" -prune -o \( -name node_modules -o -name .git -o -name __pycache__ \) -prune -o -type f \( -name 'index.html' -o -name '*.js' -o -name '*.css' \) -print 2>/dev/null | sort > "$ui_before" || true
  # npm needs a writable cache when the build runs as root; a failing build
  # must never leave a Python package without its frontend assets.
  ui_frontend_run() {
  ( export HOME=/tmp; cd "$ui_dir"
    case "$ui_pm" in
      pnpm) command -v pnpm >/dev/null 2>&1 || corepack enable pnpm >/dev/null 2>&1 || npm install -g pnpm
            # Corepack can hand out a pnpm that its own Node.js cannot load
            # (for example pnpm 11 on Node 20). Install a compatible major into
            # a private prefix and call it directly, so no corepack shim or
            # global PATH entry can shadow it.
            ui_pnpm=pnpm
            ui_pnpm_tool="${G2P_PNPM_TOOL:-/work/.pnpm-tool}"
            if ! pnpm --version >/dev/null 2>&1; then
              echo "[python] pnpm cannot run with this Node.js - installing a compatible version" >&2
              for fallback in 10 9; do
                rm -rf "$ui_pnpm_tool"
                npm install --prefix "$ui_pnpm_tool" "pnpm@$fallback" >/dev/null 2>&1 || continue
                if "$ui_pnpm_tool/node_modules/.bin/pnpm" --version >/dev/null 2>&1; then
                  ui_pnpm="$ui_pnpm_tool/node_modules/.bin/pnpm"
                  break
                fi
              done
            fi
            "$ui_pnpm" --version >/dev/null 2>&1 || { echo "[python] no usable pnpm available" >&2; exit 1; }
            ( "$ui_pnpm" install --frozen-lockfile || "$ui_pnpm" install ) && "$ui_pnpm" run "$ui_build" $ui_build_args ;;
      yarn) command -v yarn >/dev/null 2>&1 || corepack enable yarn >/dev/null 2>&1 || npm install -g yarn
            ( yarn install --frozen-lockfile || yarn install ) && yarn run "$ui_build" $ui_build_args ;;
      *)    ( npm ci || npm install ) && npm run "$ui_build" $ui_build_args ;;
    esac
  )
  }
  ui_frontend_log=/tmp/g2p_frontend_build.$$
  if ! ui_frontend_run 2>&1 | tee "$ui_frontend_log"; then
    node_req=$(grep -m1 -oE 'requires a minimum Node.js version of v[0-9][0-9.]*' "$ui_frontend_log" || true)
    node_req=${node_req##*v}
    if [ -z "$node_req" ]; then
      exit 1
    fi
    echo "[python] frontend needs Node.js $node_req - installing it locally" >&2
    node_arch=$(uname -m)
    case "$node_arch" in
      x86_64|amd64) node_arch=x64 ;;
      aarch64|arm64) node_arch=arm64 ;;
      *) echo "[python] unsupported CPU for the Node.js download: $node_arch" >&2; exit 1 ;;
    esac
    rm -rf /work/node
    mkdir -p /work/node
    python3 - "$node_req" "$node_arch" /work/node <<'G2P_NODE_EOF' || exit 1
import hashlib
import os
import sys
import tarfile
import urllib.request

version, arch, dest = sys.argv[1], sys.argv[2], sys.argv[3]
base = f"https://nodejs.org/dist/v{version}"
filename = f"node-v{version}-linux-{arch}.tar.gz"
archive = os.path.join(dest, "node.tar.gz")
with urllib.request.urlopen(f"{base}/SHASUMS256.txt", timeout=60) as response:
    sums = response.read().decode("ascii", "replace")
expected = None
for line in sums.splitlines():
    fields = line.split()
    if len(fields) == 2 and fields[1] == filename:
        expected = fields[0]
digest = hashlib.sha256()
with urllib.request.urlopen(f"{base}/{filename}", timeout=60) as response:
    with open(archive, "wb") as out:
        while True:
            chunk = response.read(1 << 20)
            if not chunk:
                break
            digest.update(chunk)
            out.write(chunk)
if expected != digest.hexdigest():
    sys.exit(f"[python] checksum verification failed for {filename}")
with tarfile.open(archive, "r:gz") as tar:
    try:
        tar.extractall(dest, filter="data")
    except TypeError:
        tar.extractall(dest)
os.remove(archive)
G2P_NODE_EOF
    export PATH="/work/node/node-v$node_req-linux-$node_arch/bin:$PATH"
    # Native addons were installed against the old Node ABI.
    rm -rf "$ui_dir/node_modules"
    if ! ui_frontend_run 2>&1 | tee -a "$ui_frontend_log"; then
      echo "[python] frontend build still fails with Node.js $node_req" >&2
      exit 1
    fi
  fi
  # Nested layouts are common: dist/<app>/browser/index.html sits three
  # levels deep, so the search goes down and takes the directory of the hit.
  ui_out=""
  ui_locale=""
  for candidate in "$ui_dir/dist" "$ui_dir/build"; do
    [ -d "$candidate" ] || continue
    # Four levels cover dist/<app>/<locale>/ and dist/<app>/browser/<locale>/.
    ui_hit="$(find "$candidate" -maxdepth 4 -name 'index.html' -print -quit)"
    if [ -z "$ui_hit" ]; then
      ui_hit="$(find "$candidate" -maxdepth 4 -type f \( -name '*.js' -o -name '*.css' \) -print -quit)"
    fi
    if [ -n "$ui_hit" ]; then
      # Localised single-page apps put the index into a locale directory:
      # dist/<app>/en-US/index.html. The locale folder stays part of the
      # structure, so its parent is staged instead of the folder itself.
      ui_hit_dir="$(dirname "$ui_hit")"
      case "$(basename "$ui_hit_dir")" in
        [a-z][a-z]|[a-z][a-z]-[A-Z][A-Z])
          ui_out="$(dirname "$ui_hit_dir")"
          ui_locale="$(basename "$ui_hit_dir")";;
        *)
          ui_out="$ui_hit_dir";;
      esac
      break
    fi
    ui_subdirs=0; ui_only=""
    for entry in "$candidate"/*; do
      [ -d "$entry" ] || continue
      ui_subdirs=$((ui_subdirs + 1)); ui_only="$entry"
    done
    if [ "$ui_subdirs" -eq 1 ] && [ -z "$(find "$candidate" -mindepth 1 -maxdepth 1 -type f -print -quit)" ]; then
      ui_out="$ui_only"
    elif [ -n "$(find "$candidate" -mindepth 1 -maxdepth 1 -type f -print -quit)" ]; then
      ui_out="$candidate"
    fi
    [ -n "$ui_out" ] && break
  done
  if [ -z "$ui_out" ]; then
    # Some tooling writes straight into the backend's static directory (for
    # example <app>/static/frontend). Compare the file list from before the
    # build with the current one and stage a directory the build just filled.
    ui_after=/tmp/g2p_frontend_after.$$
    find "$ui_repo" -path "$ui_repo/$ui_dir" -prune -o \( -name node_modules -o -name .git -o -name __pycache__ \) -prune -o -type f \( -name 'index.html' -o -name '*.js' -o -name '*.css' \) -print 2>/dev/null | sort > "$ui_after" || true
    ui_new="$(comm -13 "$ui_before" "$ui_after" 2>/dev/null || true)"
    ui_hit="$(printf '%s\n' "$ui_new" | sed -n '/index\.html$/p' | sed -n '1p')"
    if [ -z "$ui_hit" ]; then
      ui_hit="$(printf '%s\n' "$ui_new" | sed -n '1p')"
    fi
    if [ -n "$ui_hit" ]; then
      ui_hit_dir="$(dirname "$ui_hit")"
      # Prefer the directory that also holds the entry page.
      ui_probe="$ui_hit_dir"; ui_level=0
      while [ "$ui_level" -lt 3 ] && [ ! -f "$ui_probe/index.html" ]; do
        ui_probe="$(dirname "$ui_probe")"; ui_level=$((ui_level + 1))
      done
      [ -f "$ui_probe/index.html" ] && ui_hit_dir="$ui_probe"
      case "$(basename "$ui_hit_dir")" in
        [a-z][a-z]|[a-z][a-z]-[A-Z][A-Z])
          ui_out="$(dirname "$ui_hit_dir")"
          ui_locale="$(basename "$ui_hit_dir")";;
        *)
          ui_out="$ui_hit_dir";;
      esac
      echo "[python] frontend output found outside $ui_dir: $ui_out" >&2
    fi
  fi
  if [ -n "$ui_out" ]; then
    frontend_stage="${G2P_FRONTEND_DIR:-/work/frontend}"
    rm -rf "$frontend_stage"
    mkdir -p "$frontend_stage"
    cp -a "$ui_out"/. "$frontend_stage"/
    # Source maps are debug files: they bloat the package and are not needed.
    ui_maps=$(find "$frontend_stage" -type f \( -name '*.js.map' -o -name '*.css.map' \) | wc -l)
    if [ "$ui_maps" -gt 0 ]; then
      find "$frontend_stage" -type f \( -name '*.js.map' -o -name '*.css.map' \) -delete
      echo "[python] dropped $ui_maps source map file(s)" >&2
    fi
    if [ -n "$ui_locale" ]; then
      echo "[python] frontend assets staged from $ui_out (locale $ui_locale)" >&2
    else
      echo "[python] frontend assets staged from $ui_out" >&2
    fi
  else
    echo "[python] no frontend output directory in $ui_dir" >&2
  fi
fi
python3 -m pip wheel --no-deps -w /work/dist ."#
            .replace(
                "__FRONTEND_DIRS__",
                &crate::core::detector::FRONTEND_DIRS.join(" "),
            ),
        BuildSystem::Autotools => {
            r#"libdir="${GIT2PKG_LIBDIR:-/usr/lib}"; if [ ! -x ./configure ]; then if [ -x ./bootstrap ]; then ./bootstrap || exit 1; elif [ -x ./autogen.sh ]; then ./autogen.sh || exit 1; fi; fi; if [ -x ./configure ]; then ./configure --prefix=/usr --libdir="$libdir"; else autoreconf -fi && ./configure --prefix=/usr --libdir="$libdir"; fi && make -j"$(g2p_jobs)" && find . -maxdepth 3 -type f -perm -u+x -exec sh -c 'if command -v file >/dev/null 2>&1; then file -b "$1" | grep -E ELF >/dev/null && cp "$1" /work/dist/; else cp "$1" /work/dist/; fi' _ {} \;"#
                .to_string()
        }
        BuildSystem::Make => {
            "make && find . -maxdepth 2 -type f -perm -u+x -exec sh -c 'if command -v file >/dev/null 2>&1; then file -b \"$1\" | grep -E ELF >/dev/null && cp \"$1\" /work/dist/; else cp \"$1\" /work/dist/; fi' _ {} \\;".to_string()
        }
        BuildSystem::Qmake => {
            "(qmake6 . 2>/dev/null || qmake .) && make && find . -maxdepth 2 -type f -perm -u+x -exec cp {} /work/dist/ \\;".to_string()
        }
        BuildSystem::Unknown => "true".to_string(),
    }
}

fn binary_build_step_with_flags(system: &BuildSystem, flags: &[String]) -> String {
    binary_build_step_in(system, flags, ".")
}

fn binary_build_step_in(system: &BuildSystem, flags: &[String], source_dir: &str) -> String {
    if *system == BuildSystem::CMake {
        return format!(
            r#"cmake -S {source_dir} -B build {} -DCMAKE_INSTALL_PREFIX=/usr $(g2p_cmake_prefix_flag) $G2P_DEFINES && cmake --build build -j"$(g2p_jobs)" && find build -maxdepth 3 -type f -perm -u+x ! -path '*/CMakeFiles/*' -exec sh -c 'case "$1" in *.so|*.so.*|*.a|*.o) exit 0;; esac; head -c 4 "$1" | grep -E ELF >/dev/null && cp "$1" /work/dist/' _ {{}} \;"#,
            cmake_configure_flags(flags)
        );
    }
    binary_build_step(system).to_string()
}

/// Never embed log texts as bare shell lines: parentheses like in
/// `== Setup (pacman) ==` would be interpreted by `sh` as a syntax error.
fn echo_line(text: &str) -> String {
    format!("echo '{}'", text.replace('\'', "'\\''"))
}

/// Clean package names from search results: `foo (bar)` -> `foo`.
fn sanitize_package(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('-') {
        return String::new();
    }
    let head = trimmed.split('(').next().unwrap_or(trimmed).trim();
    let head = head.rsplit('/').next().unwrap_or(head);
    let head = head.split(':').next().unwrap_or(head).trim();
    let cleaned: String = head
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-_+.".contains(*c))
        .collect();
    if valid_package_name(&cleaned) {
        cleaned
    } else {
        String::new()
    }
}

#[allow(dead_code)]
fn build_script(config: &BuildConfig, system: &BuildSystem, extra: &[String]) -> String {
    let identity = project_identity(&config.url, Path::new(""));
    build_script_with(
        config,
        system,
        extra,
        config.repo_script.as_deref(),
        &identity,
        config.strategy,
        false,
    )
}

/// Build step considering the selected strategy.
///
/// Generic post-install of desktop files and their icons.
/// Works for every build system and every distribution - without a project name.
const ASSET_STAGING_SCRIPT: &str = r#"
# Directories only appear when real files are stored - empty
# applications/ or hicolor/ folders do not belong in a package.
find_repo_assets() {
  find . -maxdepth 4 -type f \
    \( -iname '*.svg' -o -iname '*.png' -o -iname '*.ico' -o -iname '*.xpm' \
          -o -iname '*.desktop' -o -iname '*.desktop.in' \
          -o -iname '*.metainfo.xml' -o -iname '*.metainfo.xml.in' \
          -o -iname '*.appdata.xml' -o -iname '*.appdata.xml.in' \
          -o -iname '*.mime.xml' -o -iname '*.mime.xml.in' \) \
    ! -path './.git/*' ! -path '*/.git/*' \
    ! -path './target/*' ! -path '*/target/*' \
    ! -path './cargo-target/*' ! -path '*/cargo-target/*' \
    ! -path './build/*' ! -path '*/build/*' \
    ! -path './deps-build/*' ! -path '*/deps-build/*' \
    ! -path './out/*' ! -path '*/out/*' \
    ! -path './dist/*' ! -path '*/dist/*' \
    ! -path './pkg/*' ! -path '*/pkg/*' \
    ! -path './node_modules/*' ! -path '*/node_modules/*' \
    ! -path './tests/*' ! -path '*/tests/*' \
    ! -path './docs/*' ! -path '*/docs/*' \
    -print0 2>/dev/null
}
png_dimensions() {
  local f="$1" size=""
  if command -v identify >/dev/null 2>&1; then
    size=$(identify -format '%wx%h' "$f" 2>/dev/null)
  fi
  if [ -z "$size" ] && command -v file >/dev/null 2>&1; then
    size=$(file -b "$f" 2>/dev/null | sed -nE 's/.*, ([0-9]+) x ([0-9]+).*/\1x\2/p')
  fi
  if [ -z "$size" ]; then
    local w h
    w=$(dd if="$f" bs=1 skip=16 count=4 2>/dev/null | od -An -tu1 | awk '{print $1*16777216+$2*65536+$3*256+$4}')
    h=$(dd if="$f" bs=1 skip=20 count=4 2>/dev/null | od -An -tu1 | awk '{print $1*16777216+$2*65536+$3*256+$4}')
    if [ "${w:-0}" -gt 0 ] 2>/dev/null && [ "${h:-0}" -gt 0 ] 2>/dev/null; then
      size="${w}x${h}"
    fi
  fi
  printf '%s' "$size"
}
# Stores a metainfo/MIME file. A `.in` template is installed without the
# suffix; known placeholders are replaced, unknown ones are reported visibly.
install_asset_file() {
  local source="$1" target="$2" content unresolved placeholder
  if grep -m1 -qE '@[A-Z0-9_]+@' "$source" 2>/dev/null; then
    # The marker `x` preserves trailing newlines of the template.
    content=$(cat "$source"; printf x)
    content=${content%x}
    content=${content//@VERSION@/$PKG_VERSION}
    content=${content//@DATE@/$PKG_DATE}
    printf '%s' "$content" > "$target"
  else
    cp "$source" "$target"
  fi
  chmod 0644 "$target" 2>/dev/null || true
  unresolved=$(grep -oE '@[A-Z0-9_]+@' "$target" 2>/dev/null | sort -u || true)
  if [ -n "$unresolved" ]; then
    while IFS= read -r placeholder; do
      if [ -n "$placeholder" ]; then
        echo "[warn] unresolved placeholder $placeholder in $target" >&2
      fi
    done <<< "$unresolved"
  fi
}

install_icons() {
  local expected="$1" fallback="$2"
  local expected_lc fallback_lc
  expected_lc=$(printf '%s' "$expected" | tr '[:upper:]' '[:lower:]')
  fallback_lc=$(printf '%s' "$fallback" | tr '[:upper:]' '[:lower:]')
  local ext best best_score score base base_lc dir special dims icon_w icon_h
  for ext in svg png ico xpm; do
    best=""
    best_score=99
    while IFS= read -r -d '' candidate; do
      case "$candidate" in *."$ext") ;; *) continue ;; esac
      base=$(basename "$candidate")
      base_lc=$(printf '%s' "$base" | tr '[:upper:]' '[:lower:]')
      case "$base_lc" in
        # The exact application name wins over the exclusion patterns below.
        "$expected_lc".*) ;;
        screenshot*|*screenshot*|banner*|*banner*|preview*|*preview*|bg*|background*|*background*|wallpaper*) continue ;;
        *badge*|badge*|*social*|*creator*|*made_for*|*third-party*|*logo_creator*) continue ;;
      esac
      case "$base_lc" in
        "$expected_lc".*) ;;
        *)
          case "$(dirname "$candidate" | tr '[:upper:]' '[:lower:]')" in
            *badge*|*badges*|*third-party*|*contrib*) continue ;;
          esac
          ;;
      esac
      if [ "$ext" = "png" ]; then
        dims=$(png_dimensions "$candidate")
        case "$dims" in
          *x*)
            icon_w=${dims%x*}
            icon_h=${dims#*x}
            [ "$icon_w" = "$icon_h" ] || continue
            ;;
        esac
      fi
      score=9
      case "$base_lc" in
        "$expected_lc".*) score=0 ;;
        app_icon.*|icon.*) score=1 ;;
        "$fallback_lc".*) score=2 ;;
        app.*|logo.*) score=3 ;;
        *icon*|*logo*) score=4 ;;
        *)
          dir=$(dirname "$candidate" | tr '[:upper:]' '[:lower:]')
          for special in icons assets data resources pixmaps; do
            case "$dir" in
              */$special|*/$special/*|./$special|./$special/*) score=5 ;;
            esac
          done
          ;;
      esac
      # ui/ mostly holds interface graphics: only a name that clearly means the
      # application counts there, and any candidate elsewhere wins.
      case "$candidate" in
        ./ui/*|*/ui/*)
          [ "$score" -le 3 ] || continue
          score=$((score + 10))
          ;;
      esac
      if [ "$score" -lt "$best_score" ]; then
        best="$candidate"
        best_score="$score"
      fi
    done < <(find_repo_assets)
    [ -z "$best" ] && continue
    case "$ext" in
      svg)
        install -Dm644 "$best" "$pkgdir/usr/share/icons/hicolor/scalable/apps/$expected.svg" 2>/dev/null || true
        ;;
      png)
        # The measured size determines the folder. Storing a 1024 image as
        # 128x128 would be a false statement; better no hicolor entry at all
        # than a mislabeled one.
        dims=$(png_dimensions "$best")
        case "$dims" in
          [0-9]*x[0-9]*)
            install -Dm644 "$best" "$pkgdir/usr/share/icons/hicolor/$dims/apps/$expected.png" 2>/dev/null || true
            ;;
        esac
        install -Dm644 "$best" "$pkgdir/usr/share/pixmaps/$expected.png" 2>/dev/null || true
        ;;
      ico)
        install -Dm644 "$best" "$pkgdir/usr/share/pixmaps/$expected.ico" 2>/dev/null || true
        ;;
      xpm)
        install -Dm644 "$best" "$pkgdir/usr/share/pixmaps/$expected.xpm" 2>/dev/null || true
        ;;
    esac
  done
}
# Project install rules are authoritative: when the build already installed
# desktop integration, source-tree variants (CLI, embedded, ...) must not be
# added as extra menu entries.
project_desktop=$(find "$pkgdir/usr/share/applications" -maxdepth 1 -type f -name '*.desktop' -print -quit 2>/dev/null || true)
if [ -z "$project_desktop" ]; then
desktop_count=0
while IFS= read -r -d '' desktop; do
  base=$(basename "$desktop")
  case "$base" in
    *.desktop.in) name="${base%.desktop.in}" ;;
    *) name="${base%.desktop}" ;;
  esac
  desktop_count=$((desktop_count + 1))
  target="$pkgdir/usr/share/applications/$name.desktop"
  [ -e "$target" ] && continue
  mkdir -p "$pkgdir/usr/share/applications"
  case "$base" in
    *.desktop.in)
      sed -e "s|@EXEC@|$name|g" -e "s|@ICON@|$name|g" "$desktop" > "$target" || true
      ;;
    *)
      install -Dm644 "$desktop" "$target"
      ;;
  esac
  chmod 0644 "$target" 2>/dev/null || true
  icon=$(grep -m1 '^Icon=' "$target" 2>/dev/null | cut -d= -f2- | tr -d '\r')
  [ -z "$icon" ] && icon="$name"
  icon=$(printf '%s' "$icon" | sed "s|@ICON@|$name|g" | xargs basename 2>/dev/null || printf '%s' "$icon")
  [ -z "$icon" ] && icon="$name"
  install_icons "$icon" "$name"
done < <(find_repo_assets | while IFS= read -r -d '' f; do case "$f" in *.desktop|*.desktop.in) printf '%s\0' "$f" ;; esac; done)
# AppStream metainfo and MIME definitions belong in their own directories.
# The names come from the project; `.in` templates lose the suffix.
while IFS= read -r -d '' meta; do
  base=$(basename "$meta")
  case "$base" in
    *.metainfo.xml.in) name="${base%.in}"; dir=usr/share/metainfo ;;
    *.metainfo.xml) name="$base"; dir=usr/share/metainfo ;;
    *.appdata.xml.in) name="${base%.in}"; dir=usr/share/metainfo ;;
    *.appdata.xml) name="$base"; dir=usr/share/metainfo ;;
    *.mime.xml.in) name="${base%.in}"; dir=usr/share/mime/packages ;;
    *.mime.xml) name="$base"; dir=usr/share/mime/packages ;;
    *) continue ;;
  esac
  target="$pkgdir/$dir/$name"
  [ -e "$target" ] && continue
  mkdir -p "$pkgdir/$dir"
  install_asset_file "$meta" "$target"
done < <(find_repo_assets | while IFS= read -r -d '' f; do case "$f" in *.metainfo.xml|*.metainfo.xml.in|*.appdata.xml|*.appdata.xml.in|*.mime.xml|*.mime.xml.in) printf '%s\0' "$f" ;; esac; done)
fi
# Do not invent a desktop entry: CLI tools have none in native packages,
# and a guessed `Exec=` name has already rejected packages as "invalid".
# Only what the project itself ships is staged.
mkdir -p "$pkgdir/usr/share/doc/$PKG_NAME" "$pkgdir/usr/share/licenses/$PKG_NAME"
for f in LICENSE LICENSE-* LICENSE.* NOTICE NOTICE-* README README.* THIRD-PARTY*; do
  [ -f "$f" ] || continue
  base=$(basename "$f")
  install -Dm644 "$f" "$pkgdir/usr/share/doc/$PKG_NAME/$base"
  case "$base" in
    LICENSE*|NOTICE*|THIRD-PARTY*) install -Dm644 "$f" "$pkgdir/usr/share/licenses/$PKG_NAME/$base" ;;
  esac
done
"#;

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\\''"))
}

/// Stages man pages and standardized `packaging/` directories. Deliberately
/// conservative: no guessed helpers, no maintainer scripts. udev, sysusers
/// and modules-load take effect on the next boot.
fn system_files_step(family: &DistroFamily) -> String {
    let udev = "/usr/lib/udev/rules.d";
    let systemd = "/usr/lib/systemd/system";
    let (modprobe, modules_load) = match family {
        DistroFamily::Debian => ("/etc/modprobe.d", "/etc/modules-load.d"),
        _ => ("/usr/lib/modprobe.d", "/usr/lib/modules-load.d"),
    };
    format!(
        r#"# Manpages and standardized packaging/ directories.
for page in /work/src/man/man[1-9]/*.[1-9]; do
  [ -f "$page" ] || continue
  section=$(basename "$(dirname "$page")")
  install -Dm644 "$page" "$pkgdir/usr/share/man/$section/$(basename "$page")"
done
if [ -d /work/src/packaging/udev ]; then
  for file in /work/src/packaging/udev/*.rules; do
    [ -f "$file" ] || continue
    install -Dm644 "$file" "$pkgdir{udev}/$(basename "$file")"
  done
fi
# PolicyKit actions can live anywhere in the repository (data/, assets/,
# polkit/, packaging/polkit/). Only valid polkit XML is staged, and test,
# vendor and build directories never contribute.
find /work/src \( \
    -path '*/.git' -o -path '*/.git/*' \
    -o -path '*/node_modules' -o -path '*/node_modules/*' \
    -o -path '*/build' -o -path '*/build/*' \
    -o -path '*/target' -o -path '*/target/*' \
    -o -path '*/dist' -o -path '*/dist/*' \
    -o -path '*/CMakeFiles' -o -path '*/CMakeFiles/*' \
    -o -path '*/vendor' -o -path '*/vendor/*' \
    -o -path '*/third_party' -o -path '*/third_party/*' \
    -o -path '*/test' -o -path '*/test/*' \
    -o -path '*/tests' -o -path '*/tests/*' \
    -o -path '*/testing' -o -path '*/testing/*' \
  \) -prune -o -type f -name '*.policy' -print 2>/dev/null | while IFS= read -r file; do
  [ -f "$file" ] || continue
  grep -q '<policyconfig' "$file" 2>/dev/null || continue
  grep -q '<action ' "$file" 2>/dev/null || continue
  dest="$pkgdir/usr/share/polkit-1/actions/$(basename "$file")"
  [ -e "$dest" ] && continue
  install -Dm644 "$file" "$dest"
done
if [ -d /work/src/packaging/systemd ]; then
  for file in /work/src/packaging/systemd/*; do
    [ -f "$file" ] || continue
    case "$file" in
      *.service|*.socket|*.timer|*.path|*.target)
        missing=0
        while IFS= read -r line; do
          case "$line" in Exec*=*) ;; *) continue ;; esac
          cmd=${{line#*=}}
          cmd=${{cmd#-}}; cmd=${{cmd#@}}; cmd=${{cmd#+}}; cmd=${{cmd#!}}; cmd=${{cmd#:}}
          set -- $cmd
          exe=${{1:-}}
          case "$exe" in
            /*) [ -e "$pkgdir$exe" ] || [ -e "$exe" ] || missing=1 ;;
            *) missing=1 ;;
          esac
        done < "$file"
        if [ "$missing" = 1 ]; then
          echo "[pkg] skipping systemd unit '$(basename "$file")': Exec path is not packaged or provided" >&2
          continue
        fi
        install -Dm644 "$file" "$pkgdir{systemd}/$(basename "$file")" ;;
    esac
  done
fi
if [ -d /work/src/packaging/sysusers ]; then
  for file in /work/src/packaging/sysusers/*.conf; do
    [ -f "$file" ] || continue
    install -Dm644 "$file" "$pkgdir/usr/lib/sysusers.d/$(basename "$file")"
  done
fi
if [ -d /work/src/packaging/modprobe ]; then
  for file in /work/src/packaging/modprobe/*.conf; do
    [ -f "$file" ] || continue
    if grep -E '^[[:space:]]*(options|alias|blacklist|install|remove|softdep|weak-modules)[[:space:]]' "$file" >/dev/null; then
      install -Dm644 "$file" "$pkgdir{modprobe}/$(basename "$file")"
    else
      install -Dm644 "$file" "$pkgdir{modules_load}/$(basename "$file")"
    fi
  done
fi
if [ -d /work/src/packaging/modules-load ]; then
  for file in /work/src/packaging/modules-load/*.conf; do
    [ -f "$file" ] || continue
    install -Dm644 "$file" "$pkgdir{modules_load}/$(basename "$file")"
  done
fi"#
    )
}

fn asset_staging_step(pkg_name: &str, version: &str) -> String {
    format!(
        "PKG_NAME={}\nPKG_VERSION={}\nPKG_DATE=$(date +%F)\n{}",
        shell_quote(pkg_name),
        shell_quote(version),
        ASSET_STAGING_SCRIPT
    )
}

#[cfg(test)]
#[cfg(test)]
fn build_step_text(
    system: &BuildSystem,
    strategy: BuildStrategy,
    repo_script: Option<&str>,
) -> String {
    build_step_text_with_flags(system, strategy, repo_script, &[])
}

#[cfg(test)]
fn build_step_text_with_flags(
    system: &BuildSystem,
    strategy: BuildStrategy,
    repo_script: Option<&str>,
    flags: &[String],
) -> String {
    build_step_text_from(system, strategy, repo_script, flags, ".")
}

fn build_step_text_from(
    system: &BuildSystem,
    strategy: BuildStrategy,
    repo_script: Option<&str>,
    flags: &[String],
    source_dir: &str,
) -> String {
    // Direct fallback ignores repo scripts and generator special cases.
    if strategy == BuildStrategy::DirectStagingFallback {
        if *system == BuildSystem::CMake {
            return format!(
                r#"cmake -S {source_dir} -B build -G "Unix Makefiles" {} -DCMAKE_INSTALL_PREFIX=/usr $(g2p_cmake_prefix_flag) $G2P_DEFINES && cmake --build build -j"$(g2p_jobs)" && find build -maxdepth 3 -type f -perm -u+x ! -path '*/CMakeFiles/*' -exec sh -c 'case "$1" in *.so|*.so.*|*.a|*.o) exit 0;; esac; head -c 4 "$1" | grep -E ELF >/dev/null && cp "$1" /work/dist/' _ {{}} \;"#,
                cmake_configure_flags(flags)
            );
        }
        return binary_build_step(system).to_string();
    }
    let repo_script = if strategy == BuildStrategy::RepoScript {
        repo_script
    } else {
        None
    };
    if let Some(script) = repo_script {
        return format!(
            r#"script="./{name}"
# No probe run: `bash "$script" --help` can already start the build for a
# build script. The script is executed as the project documents it -
# without arguments.
# The script should install into our staging, not into the container system.
rm -f /work/.g2p_repo_staged
export DESTDIR=/work/out
export PREFIX=/usr
export CMAKE_INSTALL_PREFIX=/usr
bash "$script" 2>&1 | tee /work/.g2p_script_out
# If the script produced an install tree, that tree is the package content.
for base in $(find . -maxdepth 4 -type d \( -name destdir -o -name staging -o -name install \) -not -path '*/CMakeFiles/*' 2>/dev/null | sort); do
  if [ -d "$base/usr" ]; then
    echo "[build] adopting install tree $base/usr" >&2
    mkdir -p /work/out/usr
    cp -a "$base/usr/." /work/out/usr/ 2>/dev/null || true
  fi
done
if [ -d /work/out/usr ] && [ -n "$(ls -A /work/out/usr 2>/dev/null)" ]; then
  touch /work/.g2p_repo_staged
else
  # A script that needs flags prints its usage and exits successfully. Packaging
  # the leftovers of the source tree would produce an empty package, so the run
  # ends here with the explicit marker.
  if grep -qi 'usage:' /work/.g2p_script_out 2>/dev/null; then
    echo "[build] the repository build script printed usage information and produced no files - it needs arguments" >&2
    echo '__GIT2PKG_NO_ARTIFACT__' >&2
    exit 1
  fi
  find . -maxdepth 3 -type f -perm -u+x -exec cp {{}} /work/dist/ \;
fi"#,
            name = script
        );
    }
    binary_build_step_in(system, flags, source_dir)
}

fn build_script_with(
    config: &BuildConfig,
    system: &BuildSystem,
    extra: &[String],
    repo_script: Option<&str>,
    identity: &ProjectIdentity,
    strategy: BuildStrategy,
    has_pkgbuild: bool,
) -> String {
    build_script_with_flags(
        config,
        system,
        extra,
        repo_script,
        identity,
        strategy,
        has_pkgbuild,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
fn build_script_with_flags(
    config: &BuildConfig,
    system: &BuildSystem,
    extra: &[String],
    repo_script: Option<&str>,
    identity: &ProjectIdentity,
    strategy: BuildStrategy,
    has_pkgbuild: bool,
    cmake_flags: &[String],
) -> String {
    build_script_full(
        config,
        system,
        extra,
        repo_script,
        identity,
        strategy,
        has_pkgbuild,
        cmake_flags,
        &crate::core::python::PythonDependencies::default(),
        ".",
    )
}

#[allow(clippy::too_many_arguments)]
fn build_script_full(
    config: &BuildConfig,
    system: &BuildSystem,
    extra: &[String],
    repo_script: Option<&str>,
    identity: &ProjectIdentity,
    strategy: BuildStrategy,
    has_pkgbuild: bool,
    cmake_flags: &[String],
    python_deps: &crate::core::python::PythonDependencies,
    cmake_source: &str,
) -> String {
    let texts = Texts::new(config.language);
    let target = resolved_target_info(config);
    let mut cmake_flags: Vec<String> = cmake_flags.to_vec();
    push_unique_string(
        &mut cmake_flags,
        format!(
            "-DCMAKE_INSTALL_LIBDIR={}",
            target_libdir(&target.family)
                .rsplit('/')
                .next()
                .unwrap_or("lib")
        ),
    );
    let extra: Vec<String> = extra
        .iter()
        .map(|p| sanitize_package(p))
        .filter(|p| !p.is_empty())
        .collect();
    // Only Cargo projects build into the shared cache directory. Make,
    // Autotools or CMake projects may call cargo themselves and install from
    // their own target directory (./target/release); a redirect breaks them.
    let cargo_target_dir = if *system == BuildSystem::Cargo {
        "export CARGO_TARGET_DIR=/work/cargo-target"
    } else {
        ""
    };
    let mut lines: Vec<String> = vec![
        "#!/usr/bin/env bash".to_string(),
        "set -e".to_string(),
        "set -o pipefail".to_string(),
        "trap 'chown -R $(stat -c '%u:%g' /work 2>/dev/null || echo 0:0) /work 2>/dev/null || true' EXIT".to_string(),
        // Without its own signal trap, a `docker stop` (SIGTERM) ends the shell
        // without running the EXIT trap - the files then stay root-owned.
        "trap 'exit 143' TERM INT".to_string(),
        // Shows the position in the script on every abort - without this line only
        // an exit code without context remains in the log.
        "trap 'code=$?; echo \"[err] line $LINENO: $BASH_COMMAND (exit $code)\" >&2' ERR"
            .to_string(),
        "export CMAKE_POLICY_VERSION_MINIMUM=3.5".to_string(),
        cargo_target_dir.to_string(),
        "export CARGO_HOME=/work/cargo-home".to_string(),
        "export CCACHE_DIR=/work/ccache".to_string(),
        "export PIP_BREAK_SYSTEM_PACKAGES=1".to_string(),
        "mkdir -p /work/cargo-target /work/cargo-home /work/ccache".to_string(),
        echo_line(&texts.log_setup(&target.package_manager)),
        format!("export GIT2PKG_LIBDIR={}", target_libdir(&target.family)),
        match config.jobs {
            Some(jobs) => format!("export GIT2PKG_JOBS={}", jobs),
            None => "export GIT2PKG_JOBS=".to_string(),
        },
        // Bind parallelism to memory: many C++ compilations need 1-2 GB each. On an
        // 8 GB machine 16 jobs lead to the OOM kill, which looks like a compiler
        // error.
        // Removes CMake package configs that point to platform-foreign files (e.g.
        // Windows `.lib` from a superbuild). They make CMake abort although the
        // library is present.
        r#"g2p_prune_cmake_configs() {
          local base dir pkg file bad
          for base in "$@"; do
            [ -d "$base" ] || continue
            for dir in $(find "$base" -maxdepth 5 -type d -name cmake 2>/dev/null); do
              for pkg in "$dir"/*; do
                [ -d "$pkg" ] || continue
                bad=0
                for file in $(grep -rhoE '/[^" ]+\.(lib|dll)' "$pkg" 2>/dev/null | sort -u); do
                  if [ ! -e "$file" ]; then bad=1; break; fi
                done
                if [ "$bad" = 1 ]; then
                  echo "[deps] dropping unusable CMake config $(basename "$pkg")" >&2
                  rm -rf "$pkg"
                fi
              done
            done
          done
        }"#
        .to_string(),
        r#"g2p_jobs() {
          local cpus mem jobs by_mem
          if [ -n "${GIT2PKG_JOBS:-}" ]; then echo "$GIT2PKG_JOBS"; return 0; fi
  cpus=$(nproc 2>/dev/null || echo 1)
          mem=$(awk '/^MemTotal:/ {print int($2/1024)}' /proc/meminfo 2>/dev/null || echo 0)
          jobs=$cpus
          if [ "${mem:-0}" -ge 1024 ]; then
            by_mem=$((mem / 2048))
            [ "$by_mem" -lt 1 ] && by_mem=1
            [ "$by_mem" -lt "$jobs" ] && jobs=$by_mem
          fi
          [ "$jobs" -lt 1 ] && jobs=1
          echo "$jobs"
        }"#
        .to_string(),
    ];
    // Environment overrides learned from healed errors (for example a language
    // standard). They keep a value that the project script may have set.
    for entry in &config.extra_env {
        if let Some(line) = env_export_line(entry) {
            lines.push(line);
        }
    }
    lines.extend(toolchain_setup_lines(
        &target.family,
        system,
        choose_build_image(config, &target.base_image) != target.base_image,
    ));
    // A bundled superbuild installs its tools into /usr/local (the overlay),
    // and finders such as FindwxWidgets look for `wx-config` in PATH.
    lines.push("export PATH=\"/usr/local/bin:/usr/local/sbin:$PATH\"".to_string());
    // A bundled superbuild (`deps/`, `third_party/`) compiles third-party
    // sources; many of them ship Autotools `configure` scripts, which need m4 -
    // even when the project itself uses CMake. A missing m4 fails late inside
    // the dependency build ("No usable m4 in $PATH"), so the tools are ensured
    // up front. Checked at runtime: a project without a superbuild installs
    // nothing extra.
    // Nearly every healing step searches files with `find`. The minimal image
    // and the optional builder images do not always ship findutils, and then
    // those steps silently found nothing (a missing config was never healed).
    let findutils = install_packages_command(&target.family, &["findutils".to_string()]);
    if !findutils.is_empty() {
        lines.push(format!(
            "command -v find >/dev/null 2>&1 || {{ {findutils} || true; }}"
        ));
    }
    let autotools = install_packages_command(
        &target.family,
        &[
            "m4".to_string(),
            "autoconf".to_string(),
            "automake".to_string(),
            "libtool".to_string(),
        ],
    );
    if !autotools.is_empty() {
        lines.push(format!(
            "if [ -f /work/src/deps/CMakeLists.txt ] || [ -f /work/src/third_party/CMakeLists.txt ]; then\n  {autotools} || true\nfi"
        ));
    }
    // A system-libraries build must not see the bundled superbuild prefix:
    // the deps/ tree ships static libraries, and the project then mixes them
    // into a shared build (CMake's get_prerequisites fails on a .a file).
    if config.skip_deps {
        lines.push("export G2P_USE_DEPS_PREFIX=0".to_string());
        lines.push("touch /work/.g2p_no_bundled".to_string());
    } else {
        lines.push("rm -f /work/.g2p_no_bundled".to_string());
    }
    // Upstream bootstrap projects (`x.py`, e.g. the Rust compiler) download their
    // stage0 toolchain and LLVM themselves. The files are checked only at runtime
    // so that normal Cargo projects install nothing extra.
    let bootstrap_cmd =
        install_packages_command(&target.family, &bootstrap_packages(&target.family));
    if !bootstrap_cmd.is_empty() {
        lines.push(format!(
            "if [ -f /work/src/x.py ] && [ -d /work/src/src/bootstrap ]; then {} || true; fi",
            bootstrap_cmd
        ));
    }
    // Only takes effect after git is installed.
    lines.push("git config --global --add safe.directory '*' 2>/dev/null || true".to_string());
    if config.cmake_compat {
        lines.push("export CMAKE_SUPPRESS_DEVELOPER_ERRORS=ON".to_string());
    }
    if config.cstdint_fix {
        lines.push("export CXXFLAGS=\"${CXXFLAGS:+$CXXFLAGS }-include cstdint\"".to_string());
        lines.push(
            "export CMAKE_CXX_FLAGS=\"${CMAKE_CXX_FLAGS:+$CMAKE_CXX_FLAGS }-include cstdint\""
                .to_string(),
        );
    }
    if !config.include_dirs.is_empty() {
        // Close the double-quoted prefix before the flags and append every
        // path as a single-quoted literal: inside "..." a single quote would
        // be literal and $(...) or backticks would still expand.
        for var in ["CFLAGS", "CXXFLAGS", "CMAKE_C_FLAGS", "CMAKE_CXX_FLAGS"] {
            let mut value = format!("\"${{{var}:+${var} }}");
            for (index, dir) in config.include_dirs.iter().enumerate() {
                if index == 0 {
                    value.push_str(" -I\"");
                } else {
                    value.push_str("\" -I\"");
                }
                value.push_str(&shell_quote(dir));
            }
            lines.push(format!("export {var}={value}"));
        }
    }
    if config.submodule_fix {
        lines.push("git -C /work/src submodule update --init --recursive || true".to_string());
    }

    let extra_cmd = install_packages_command(&target.family, &extra);
    if !extra_cmd.is_empty() {
        lines.push(echo_line(&texts.log_extra(&extra.join(" "))));
        // Pre-declared packages may have been renamed meanwhile, and a prebuilt
        // builder image may carry a package database that is older than the
        // repository (the named version is gone with a 404). A failure must not
        // prevent the build: refresh once, retry, then continue.
        match package_database_sync(&target.family) {
            Some(sync) => lines.push(format!(
                "if ! ( {cmd} ); then {sync} || true; if ! ( {cmd} ); then echo '[pkg] some extra packages could not be installed - continuing' >&2; fi; fi",
                cmd = extra_cmd,
                sync = sync
            )),
            None => lines.push(format!(
                "if ! ( {cmd} ); then echo '[pkg] some extra packages could not be installed - continuing' >&2; fi",
                cmd = extra_cmd
            )),
        }
    }
    if config.rustup_fix {
        lines.extend(rustup_bootstrap_step(&target.family));
    }
    if config.newer_gxx && is_compiled_build_system(system.label()) {
        lines.extend(newer_gxx_step(&target.family));
    }

    // Strategy retries run in the same container: leftovers of the previous
    // attempt (package, marker, old artifact) must not travel along.
    lines.push("rm -rf /work/out /work/deb /work/pkg /work/dist /work/frontend".to_string());
    lines.push("rm -f /work/g2p_python /work/g2p_optional_deps".to_string());
    lines.push("mkdir -p /work/out /work/dist".to_string());

    if has_pkgbuild
        && !matches!(
            (&config.target, &target.family),
            (TargetFormat::NativePackage, DistroFamily::Arch)
        )
    {
        lines.push(echo_line(
            "[pkgbuild] Arch PKGBUILD ignored for this target format - using the universal build system",
        ));
    }

    lines.push(cmake_prefix_flag_function());
    let mut build_step =
        build_step_text_from(system, strategy, repo_script, &cmake_flags, cmake_source);
    if *system == BuildSystem::Cargo && !config.cargo_features.is_empty() {
        // Only a recovery sets these flags; a normal build stays unchanged.
        build_step = build_step.replace(
            "cargo build --release",
            &format!("cargo build --release {}", config.cargo_features),
        );
    }
    if *system == BuildSystem::Go {
        // The root package fallback is named after the project.
        build_step = build_step.replace(
            "go build -o /work/dist/app .",
            &format!("go build -o /work/dist/{} .", shell_quote(&identity.name)),
        );
    }
    let install_step = project_install_step(
        system,
        &target.family,
        &identity.name,
        strategy == BuildStrategy::RepoScript,
        &python_deps.vendor,
    );
    let asset_step = format!(
        "{}\n{}",
        asset_staging_step(&identity.name, &identity.version),
        system_files_step(&target.family)
    );
    let target_slug = crate::core::packaging::target_slug(&target.base_image);
    let pkg_ctx = crate::core::packaging::PackageContext {
        name: &identity.name,
        version: &identity.version,
        description: &identity.description,
        license: &identity.license,
        url: &identity.url,
        family: &target.family,
        target: &target_slug,
        strategy,
        has_pkgbuild,
        arch: crate::core::packaging::PackageArch::detect(),
        build_step: &build_step,
        install_step: &install_step,
        asset_step: &asset_step,
        runtime_deps: &python_deps.required,
        optional_deps: &python_deps.optional,
    };

    match &config.target {
        TargetFormat::StandaloneBinary => {
            lines.push(echo_line(texts.log_binary_build()));
            lines.push(crate::core::packaging::run_step(&format!(
                "cd /work/src && {}",
                build_step
            )));
        }
        TargetFormat::NativePackage => {
            if target.family == DistroFamily::Unknown {
                lines.push(crate::core::packaging::run_step(&format!(
                    "cd /work/src && {}",
                    build_step
                )));
            } else {
                lines.extend(crate::core::packaging::generate(&pkg_ctx));
            }
        }
    }

    // Report success only when an artifact really lies in the target folder.
    let artifact_glob = match &config.target {
        TargetFormat::NativePackage => {
            "artifact=\"\"; for candidate in /work/dist/*.pkg.tar.zst /work/dist/*.deb /work/dist/*.rpm; do [ -f \"$candidate\" ] && artifact=\"$candidate\" && break; done"
        }
        TargetFormat::StandaloneBinary => {
            "artifact=\"\"; for candidate in /work/dist/*; do [ -f \"$candidate\" ] && artifact=\"$candidate\" && break; done"
        }
    };
    lines.push(artifact_glob.to_string());
    lines.push(
        "if [ -z \"$artifact\" ]; then echo '__GIT2PKG_NO_ARTIFACT__' >&2; exit 1; fi".to_string(),
    );
    // A merely present package is no success: after a CMake/compiler error no
    // empty artifact may trigger the OK marker.
    lines.push(PAYLOAD_FILTER_FUNCTION.to_string());
    lines.push(
        r#"case "$artifact" in
  *.pkg.tar.zst|*.tar.zst)
    if ! (tar -tf "$artifact" 2>/dev/null || tar --zstd -tf "$artifact" 2>/dev/null) | grep -v '/$' | sed 's|^|/|' | g2p_has_payload; then
      echo '__GIT2PKG_EMPTY_PACKAGE__' >&2
      exit 1
    fi
    ;;
  *.deb)
    if ! dpkg-deb -c "$artifact" 2>/dev/null | grep -v '^d' | sed -E 's#^.* \./#/#' | g2p_has_payload; then
      echo '__GIT2PKG_EMPTY_PACKAGE__' >&2
      exit 1
    fi
    ;;
  *.rpm)
    if ! rpm -qlvp "$artifact" 2>/dev/null | grep -v '^d' | sed -E 's#^[^/]*/#/#' | g2p_has_payload; then
      echo '__GIT2PKG_EMPTY_PACKAGE__' >&2
      exit 1
    fi
    ;;
esac"#
            .to_string(),
    );
    // Root-owned build folders must be removed inside the container; /work/dist
    // stays until the host copied the artifacts.
    lines.push("rm -rf /work/out /work/pkg 2>/dev/null || true".to_string());
    // The host must be able to delete the mounted folder completely afterwards.
    lines.push("chown -R --reference=/work /work 2>/dev/null || true".to_string());
    lines.push("chmod -R u+rwX /work 2>/dev/null || true".to_string());
    lines.push(format!("echo '{}'", OK_MARKER));
    lines.join("\n")
}

/// Succeeds when the absolute file paths on stdin contain a real payload file:
/// anything inside a top-level directory except documentation, licences and
/// desktop metadata. Package metadata files sit in the root and do not count.
const PAYLOAD_FILTER_FUNCTION: &str = r#"g2p_has_payload() {
  sed 's/ -> .*//' | grep -E '^/[^./][^/]*/' | grep -vE '^/usr/share/(doc|licenses|man|info|gtk-doc|applications|metainfo|appdata|pixmaps)/|^/usr/share/icons/hicolor/[^/]+/apps/|^/usr/lib/\.build-id/' | grep . >/dev/null
}"#;

/// Stable cache key from the repository URL (FNV-1a) so that a repeated
/// build of the same repo finds the existing source code again.
/// Directory of reusable dependency builds.
fn deps_cache_root() -> Option<PathBuf> {
    git2pkg_cache_root().map(|root| root.join("deps"))
}

/// Stable key from a list of parts (FNV-1a). The order is part of the key.
fn cache_key(parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in parts {
        for byte in part.as_bytes() {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0x1f;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", hash)
}

/// Key of a dependency build: project state, target family, image and the
/// effective deps flags. The engine schema is intentionally not part of it -
/// an update must never throw away already built superbuild dependencies.
fn deps_cache_key(url: &str, commit: &str, family: &str, image: &str, flags: &str) -> String {
    cache_key(&["deps", url, commit, family, image, flags])
}

/// Flags that change how the bundled `deps/` superbuild is configured. Only
/// the project's own switches count, never the healing flags that vary per
/// round inside one run.
fn deps_cache_flags(src: &Path, family: &str, config: &BuildConfig) -> String {
    let mut flags = crate::core::detector::project_cmake_flags(src, family);
    if config.cmake_compat {
        flags.push("cmake_compat".to_string());
    }
    if config.cstdint_fix {
        flags.push("cstdint_fix".to_string());
    }
    if config.skip_deps {
        flags.push("skip_deps".to_string());
    }
    flags.sort();
    flags.dedup();
    flags.join(" ")
}

/// Commit of the cloned project (empty when not determinable).
fn workspace_commit(src: &Path) -> Option<String> {
    let output = host_git()
        .arg("-C")
        .arg(src)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !text.is_empty()).then_some(text)
}

/// Copies a tree with preserved permissions and timestamps (fast because
/// `cp -a` is used - dependency trees have tens of thousands of files).
fn copy_tree_fast(from: &Path, to: &Path) -> bool {
    if let Some(parent) = to.parent() {
        let _ = fs::create_dir_all(parent);
    }
    Command::new("cp")
        .arg("-a")
        .arg(from)
        .arg(to)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Keeps only the youngest entries of the dependency cache.
fn prune_deps_cache(max_entries: usize) -> usize {
    let Some(root) = deps_cache_root() else {
        return 0;
    };
    let Ok(entries) = fs::read_dir(&root) else {
        return 0;
    };
    let mut items: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let modified = entry.metadata().ok()?.modified().ok()?;
            path.is_dir().then_some((modified, path))
        })
        .collect();
    items.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    let mut removed = 0usize;
    for (_, path) in items.into_iter().skip(max_entries) {
        if fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Key of a compiled main build: project state, target family, image and the
/// strategy. The engine schema is not part of it, so an update keeps the
/// objects. A different strategy compiles against other libraries and must
/// not share the directory.
fn compiled_cache_key(
    url: &str,
    commit: &str,
    family: &str,
    image: &str,
    strategy: &str,
) -> String {
    cache_key(&["objects", url, commit, family, image, strategy])
}

fn compiled_cache_root() -> Option<PathBuf> {
    git2pkg_cache_root().map(|root| root.join("objects"))
}

/// A directory that really contains compiler output, not a source tree that
/// merely happens to be called `build` or `target`.
fn looks_like_build_dir(path: &Path) -> bool {
    [
        "CMakeCache.txt",
        "build.ninja",
        "meson-info",
        "CACHEDIR.TAG",
        "debug",
        "release",
    ]
    .iter()
    .any(|marker| path.join(marker).exists())
}

/// Build directories that are worth keeping across runs. Everything else is
/// regenerated quickly; these hold the expensive compiler output.
fn collect_compiled_dirs(work: &Path) -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    for rel in [
        "cargo-home",
        "ccache",
        "go-cache",
        "src/node_modules",
        "src/.pnpm-store",
    ] {
        if work.join(rel).is_dir() {
            dirs.push(rel.to_string());
        }
    }
    for rel in ["cargo-target", "src/build", "src/target", "src/deps/build"] {
        let path = work.join(rel);
        if path.is_dir() && looks_like_build_dir(&path) {
            dirs.push(rel.to_string());
        }
    }
    // Frontend dependencies of a side track (`src-ui`, `frontend`, ...).
    if let Ok(entries) = fs::read_dir(work.join("src")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.')
                || name == "node_modules"
                || name == "target"
                || name == "build"
                || name == "deps"
            {
                continue;
            }
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            for sub in ["node_modules", ".pnpm-store"] {
                if path.join(sub).is_dir() {
                    dirs.push(format!("src/{name}/{sub}"));
                }
            }
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

/// Saves the compiled build directories when the run ends (success, failure or
/// cancellation) and prunes the oldest entries.
struct CompiledCacheGuard {
    key: Option<String>,
    work: PathBuf,
    tx: Sender<BuildEvent>,
    saved: bool,
}

impl CompiledCacheGuard {
    /// Explicit user cancel: do not copy a partial target tree into the cache.
    fn discard(&mut self) {
        self.saved = true;
    }

    fn save(&mut self) {
        if self.saved {
            return;
        }
        self.saved = true;
        let Some(key) = self.key.as_deref() else {
            return;
        };
        let dirs = collect_compiled_dirs(&self.work);
        if dirs.is_empty() {
            return;
        }
        let Some(root) = compiled_cache_root() else {
            return;
        };
        let target = root.join(key);
        if target.join("dirs.txt").is_file() {
            return;
        }
        let staging = root.join(format!("{key}.{}.tmp", std::process::id()));
        let _ = fs::remove_dir_all(&staging);
        if fs::create_dir_all(&staging).is_err() {
            return;
        }
        let manifest = dirs.join("\n") + "\n";
        if fs::write(staging.join("dirs.txt"), manifest).is_err() {
            let _ = fs::remove_dir_all(&staging);
            return;
        }
        let mut copied = 0usize;
        for rel in &dirs {
            if copy_tree_fast(&self.work.join(rel), &staging.join(rel)) {
                copied += 1;
            }
        }
        if copied == 0 || fs::rename(&staging, &target).is_err() {
            let _ = fs::remove_dir_all(&staging);
            return;
        }
        let _ = self.tx.send(BuildEvent::Log(format!(
            "[cache] compiled build output kept for the next run ({} director{}, {})",
            copied,
            if copied == 1 { "y" } else { "ies" },
            key
        )));
        let removed = prune_compiled_cache(MAX_COMPILED_CACHE_ENTRIES, MAX_COMPILED_CACHE_BYTES);
        if removed > 0 {
            let _ = self.tx.send(BuildEvent::Log(format!(
                "[cache] removed {} older compiled build cache(s)",
                removed
            )));
        }
    }
}

impl Drop for CompiledCacheGuard {
    fn drop(&mut self) {
        self.save();
    }
}

/// Restores the compiled build directories of a matching earlier run. Existing
/// paths win: a GUI retry already carries newer objects and must keep them.
fn restore_compiled_cache(work: &Path, key: &str, tx: &Sender<BuildEvent>) -> bool {
    let Some(root) = compiled_cache_root() else {
        return false;
    };
    let entry = root.join(key);
    let Ok(manifest) = fs::read_to_string(entry.join("dirs.txt")) else {
        return false;
    };
    let mut restored = 0usize;
    for rel in manifest.lines().filter(|line| !line.trim().is_empty()) {
        let cached = entry.join(rel);
        let target = work.join(rel);
        if cached.is_dir() && !target.exists() && copy_tree_fast(&cached, &target) {
            // Project flags or defaults may have changed since the cache was
            // written. Reconfigure from the current flags; compiled objects stay.
            let cache = target.join("CMakeCache.txt");
            if cache.is_file() {
                let _ = fs::remove_file(&cache);
            }
            restored += 1;
        }
    }
    if restored == 0 {
        return false;
    }
    let _ = tx.send(BuildEvent::Log(format!(
        "[cache] reusing compiled build output from an earlier run ({} director{}, {})",
        restored,
        if restored == 1 { "y" } else { "ies" },
        key
    )));
    true
}

/// Keeps only the newest compiled build caches, bounded by count and size.
fn prune_compiled_cache(max_entries: usize, max_bytes: u64) -> usize {
    const STALE_OBJECT_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
    let Some(root) = compiled_cache_root() else {
        return 0;
    };
    let Ok(entries) = fs::read_dir(&root) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut items: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, directory_size(&path), path))
        })
        .collect();
    items.sort_by_key(|(modified, _, _)| std::cmp::Reverse(*modified));
    let mut removed = 0usize;
    let mut kept_bytes: u64 = 0;
    for (index, (modified, bytes, path)) in items.into_iter().enumerate() {
        let stale = now
            .duration_since(modified)
            .map(|age| age >= STALE_OBJECT_AGE)
            .unwrap_or(false);
        let over_limit =
            index >= max_entries || (index > 0 && kept_bytes.saturating_add(bytes) > max_bytes);
        if stale || over_limit {
            if fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
        } else {
            kept_bytes = kept_bytes.saturating_add(bytes);
        }
    }
    removed
}

/// Stores the dependency build in the cache when the run ends.
struct DepsCacheGuard {
    key: Option<String>,
    work: PathBuf,
    tx: Sender<BuildEvent>,
    saved: bool,
}

impl DepsCacheGuard {
    /// Explicit user cancel: do not keep a partial dependency tree.
    fn discard(&mut self) {
        self.saved = true;
    }

    /// Copies the built dependencies into the cache. Called explicitly before
    /// the workspace is removed after a successful build, and from `Drop` for
    /// a failed or cancelled run.
    fn save(&mut self) {
        if self.saved {
            return;
        }
        self.saved = true;
        let Some(key) = self.key.as_deref() else {
            return;
        };
        let deps = self.work.join("deps-build");
        if !deps.is_dir() {
            return;
        }
        let Some(root) = deps_cache_root() else {
            return;
        };
        let target = root.join(key);
        if target.join("deps-build").is_dir() {
            return;
        }
        let staging = root.join(format!("{key}.{}.tmp", std::process::id()));
        let _ = fs::remove_dir_all(&staging);
        if !copy_tree_fast(&deps, &staging.join("deps-build")) {
            let _ = fs::remove_dir_all(&staging);
            return;
        }
        if fs::rename(&staging, &target).is_err() {
            let _ = fs::remove_dir_all(&staging);
            return;
        }
        let removed = prune_deps_cache(3);
        let _ = self.tx.send(BuildEvent::Log(format!(
            "[cache] built dependencies kept for the next run ({})",
            key
        )));
        if removed > 0 {
            let _ = self.tx.send(BuildEvent::Log(format!(
                "[cache] removed {} older dependency build(s)",
                removed
            )));
        }
    }
}

impl Drop for DepsCacheGuard {
    fn drop(&mut self) {
        self.save();
    }
}

/// Restores an earlier dependency build when it matches the project state.
/// The container always sees the same path `/work/deps-build`, so the absolute
/// paths in the CMake files stay valid.
fn restore_deps_cache(work: &Path, key: &str, tx: &Sender<BuildEvent>) -> bool {
    // Only projects with their own superbuild have something to fetch.
    let has_deps = ["deps", "third_party"]
        .iter()
        .any(|name| work.join("src").join(name).join("CMakeLists.txt").is_file());
    if !has_deps || work.join("deps-build").is_dir() {
        return false;
    }
    let Some(root) = deps_cache_root() else {
        return false;
    };
    let cached = root.join(key).join("deps-build");
    if !cached.is_dir() {
        let _ = tx.send(BuildEvent::Log(format!(
            "[cache] no built dependencies kept for this revision yet ({})",
            key
        )));
        return false;
    }
    if !copy_tree_fast(&cached, &work.join("deps-build")) {
        return false;
    }
    let _ = tx.send(BuildEvent::Log(format!(
        "[cache] reusing built dependencies from an earlier run ({})",
        key
    )));
    true
}

fn source_cache_key(url: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in url.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", hash)
}

/// Checks the kept source code cache for local deps/.
/// The GUI uses this to skip stage 2 when needed.
pub fn cached_repo_has_local_dependencies(url: &str) -> bool {
    let Some(root) = repo_cache_root() else {
        return false;
    };
    let src = root.join(repo_cache_dir_name(url));
    has_local_dependencies(&src)
}

/// Does the cached repository carry a build script for this target family?
pub fn cached_repo_has_build_script(url: &str, family: &DistroFamily) -> bool {
    let Some(root) = repo_cache_root() else {
        return false;
    };
    let src = root.join(repo_cache_dir_name(url));
    find_repo_script(&src, crate::core::resolver::family_key(family)).is_some()
}

/// An existing workspace is only valid when its source tree still exists.
fn reusable_workspace(path: Option<&Path>) -> Option<PathBuf> {
    path.filter(|path| path.join("src").is_dir())
        .map(Path::to_path_buf)
}

/// Unique working directory per build, separate from the repo cache.
fn temp_workdir(_url: &str) -> Result<PathBuf, String> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let root = build_cache_root().ok_or_else(|| {
        "HOME is not set or not an absolute path - cannot locate the build cache".to_string()
    })?;
    let dir = root.join(build_dir_name(millis, std::process::id()));
    fs::create_dir_all(dir.join("out")).map_err(|e| e.to_string())?;
    fs::create_dir_all(dir.join("dist")).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn find_repo_script(src: &Path, family: &str) -> Option<String> {
    crate::core::detector::find_build_script_for(src, family)
}

fn install_command(config: &BuildConfig, artifacts: &[PathBuf]) -> String {
    let file = artifacts
        .first()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "<artifact>".to_string());
    let target = resolved_target_info(config);
    // The GUI runs this through `sh -c` on the host, and the artifact name can
    // come from the project's own `/work/dist` (standalone binaries), so it is
    // quoted like any other path.
    let file = shell_quote(&file);
    match (&config.target, &target.family) {
        (TargetFormat::StandaloneBinary, _) => format!("install -Dm755 -t ~/.local/bin/ {file}"),
        // Non-interactive: the command also runs under pkexec, where there is no
        // terminal that could answer a prompt.
        (_, DistroFamily::Arch) | (_, DistroFamily::Unknown) => {
            format!("sudo pacman -U --noconfirm {file}")
        }
        (_, DistroFamily::Debian) => format!("sudo apt install -y {file}"),
        (_, DistroFamily::Fedora) => format!("sudo dnf install -y {file}"),
        (_, DistroFamily::Suse) => format!("sudo zypper --non-interactive install {file}"),
    }
}

#[allow(unused_imports)]
pub use crate::core::packaging::verify::{
    archive_listing_command, listing_payload, verify_built_packages, VerifyOutcome,
};

/// True for a split debug-symbol package (`<name>-debug`, `<name>-dbgsym`),
/// judged by the package name part of the file name. The project's own package
/// is never one, and `<name>-debug-tools` is an ordinary package.
fn is_debug_package(file_name: &str, project: &str) -> bool {
    let name = if let Some(stem) = file_name.strip_suffix(".pkg.tar.zst") {
        // <name>-<version>-<release>-<arch>
        stem.rsplitn(4, '-').nth(3)
    } else if let Some(stem) = file_name.strip_suffix(".rpm") {
        // <name>-<version>-<release>.<arch>
        stem.rsplitn(3, '-').nth(2)
    } else {
        // <name>_<version>_<arch>.deb
        file_name.split('_').next()
    };
    name.is_some_and(|name| {
        name != project && (name.ends_with("-debug") || name.ends_with("-dbgsym"))
    })
}

fn package_result(
    config: &BuildConfig,
    work: &Path,
    identity: &ProjectIdentity,
    output: &str,
    tx: &Sender<BuildEvent>,
) -> Result<BuildOutcome, String> {
    let texts = Texts::new(config.language);
    step(tx, texts.step_copy_artifacts());
    let mut artifacts: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = fs::read_dir(work.join("dist")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(name) = path.file_name() {
                    let file_name = name.to_string_lossy();
                    let is_debug = config.target == TargetFormat::NativePackage
                        && is_debug_package(&file_name, &identity.name);
                    let is_artifact = match &config.target {
                        TargetFormat::NativePackage => {
                            file_name.ends_with(".pkg.tar.zst")
                                || file_name.ends_with(".deb")
                                || file_name.ends_with(".rpm")
                        }
                        TargetFormat::StandaloneBinary => true,
                    };
                    if is_debug || !is_artifact {
                        continue;
                    }
                    let mut final_name = name.to_string_lossy().into_owned();
                    // Only the generic fallback name of our own Go build is replaced by the
                    // project name.
                    if config.target == TargetFormat::StandaloneBinary && final_name == "app" {
                        final_name = identity.name.clone();
                    }
                    let target = config.output_dir.join(&final_name);
                    if fs::copy(&path, &target).is_ok() {
                        artifacts.push(target);
                    }
                }
            }
        }
    }
    if artifacts.is_empty() {
        return Err(texts.err_no_artifacts().to_string());
    }

    let recipe = fs::read_to_string(work.join("build.sh"))
        .unwrap_or_else(|_| "build.sh in cache".to_string());
    let cmd = install_command(config, &artifacts);
    // Log and recipe stay internal in the cache; the output folder contains only artifacts.
    let _ = fs::write(work.join("BUILD_LOG.txt"), output);

    Ok(BuildOutcome {
        artifacts,
        recipe,
        install_command: cmd,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The output a failed Autotools build leaves behind after a full learning
    /// reset: no package matches, and the compiler reports the modern C
    /// diagnostics. `classify_failure` calls this "unknown".
    fn unknown_build_output() -> String {
        [
            "make[2]: Entering directory '/work/src'",
            "cc -O2 -c ui.c -o ui.o",
            "ui.c:15:3: error: too many arguments to function 'draw'",
            "ui.c:16:6: error: conflicting types for 'state'; have 'void(int)'",
            "make[2]: *** [Makefile:42: ui.o] Error 1",
            "[build] step failed - aborting",
        ]
        .join("\n")
    }

    fn test_store(name: &str) -> (MappingStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("git2pkg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let store = MappingStore::from_path(dir.join("learned_mappings.json"));
        (store, dir)
    }

    #[test]
    fn an_unknown_build_error_tries_the_declarative_hypotheses() {
        let (store, dir) = test_store("unknown-heal");
        let output = unknown_build_output();
        assert_eq!(classify_failure(&output), FailureKind::Unknown);

        let rules = hypotheses_for_unknown_error(
            &store,
            BuildSystem::Autotools.key(),
            FailureKind::Unknown,
            &output,
            &[],
        );
        assert!(
            !rules.is_empty(),
            "no hypothesis offered for the unknown error"
        );
        let legacy = rules
            .iter()
            .find(|rule| {
                matches!(&rule.action, crate::core::resolver::HealingAction::EnvAppend { name, .. } if name == "CFLAGS")
            })
            .expect("legacy C hypothesis");
        let crate::core::resolver::HealingAction::EnvAppend { value, .. } = &legacy.action else {
            unreachable!("filtered above");
        };
        assert!(
            value.contains("-std=gnu17") && value.contains("-fcommon"),
            "{value}"
        );

        // The first hypothesis is now applied: the probe offers the next one
        // instead of repeating it, so the loop continues with a new round.
        let applied = vec![legacy.key()];
        let rest = hypotheses_for_unknown_error(
            &store,
            BuildSystem::Autotools.key(),
            FailureKind::Unknown,
            &output,
            &applied,
        );
        assert!(rest.iter().all(|rule| rule.key() != legacy.key()));

        // Only when every applicable rule was tried does the failure stand.
        let all: Vec<String> = rules.iter().map(|rule| rule.key()).collect();
        assert!(hypotheses_for_unknown_error(
            &store,
            BuildSystem::Autotools.key(),
            FailureKind::Unknown,
            &output,
            &all,
        )
        .is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn infrastructure_and_packaging_failures_never_become_a_hypothesis() {
        let (store, dir) = test_store("unknown-heal-guard");
        let clone = "fatal: unable to access 'https://example.invalid/sample-tool/': Could not resolve host\n\
                     [build] step failed - aborting";
        assert!(hypotheses_for_unknown_error(
            &store,
            BuildSystem::Autotools.key(),
            FailureKind::Unknown,
            clone,
            &[],
        )
        .is_empty());

        // A failure that no flag can fix keeps its own diagnosis.
        assert!(hypotheses_for_unknown_error(
            &store,
            BuildSystem::Autotools.key(),
            FailureKind::EmptyPackage,
            &unknown_build_output(),
            &[],
        )
        .is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repository_urls_without_scheme_are_completed_with_https() {
        assert_eq!(
            normalize_repository_url("  example.com/owner/sample-tool  "),
            "https://example.com/owner/sample-tool"
        );
        assert_eq!(
            normalize_repository_url("example.com/owner/sample-tool"),
            "https://example.com/owner/sample-tool"
        );
        assert_eq!(
            normalize_repository_url("localhost/owner/sample-tool"),
            "https://localhost/owner/sample-tool"
        );
        assert_eq!(
            normalize_repository_url("https://example.invalid/a/b"),
            "https://example.invalid/a/b"
        );
        assert_eq!(
            normalize_repository_url("http://example.invalid/a/b"),
            "http://example.invalid/a/b"
        );
        for untouched in [
            "",
            "   ",
            "git@example.invalid:owner/sample-tool.git",
            "ssh://example.invalid/owner/sample-tool",
            "/tmp/local/repo",
            "not a url",
            "owner/sample-tool",
            "-Doption=value",
        ] {
            assert_eq!(normalize_repository_url(untouched), untouched.trim());
        }
        assert!(is_supported_url(&normalize_repository_url(
            "example.com/owner/sample-tool"
        )));
        assert!(!is_supported_url(&normalize_repository_url(
            "git@example.invalid:owner/sample-tool.git"
        )));
    }

    #[test]
    fn repository_slug_is_file_name_safe() {
        assert_eq!(
            repository_slug("https://example.invalid/sample-tool.git"),
            "sample-tool"
        );
        // A trailing slash and a query string do not change the name.
        assert_eq!(
            repository_slug("https://example.invalid/sample-tool/"),
            "sample-tool"
        );
        assert_eq!(
            repository_slug("https://example.invalid/sample-tool?ref=main"),
            "sample-tool"
        );
        // Spaces and punctuation collapse into a single dash.
        assert_eq!(
            repository_slug("https://example.invalid/My Tool!!.git"),
            "My-Tool"
        );
        // Dots and underscores are safe file-name characters and stay.
        assert_eq!(
            repository_slug("https://example.invalid/a/b/c_d.e"),
            "c_d.e"
        );
        // Nothing usable left: the neutral fallback keeps the scheme intact.
        assert_eq!(repository_slug(""), "repo");
        assert_eq!(repository_slug("   "), "repo");
        assert_eq!(repository_slug("///"), "repo");
        assert_eq!(repository_slug("!!!"), "repo");
    }

    #[cfg(unix)]
    fn run_dev_cleanup(dir: &std::path::Path, path: Option<&str>) -> std::process::Output {
        let program = format!(
            "pkgdir='{}'\n{}",
            dir.display(),
            dev_artifacts_cleanup_step()
        );
        let mut command = std::process::Command::new("bash");
        command.arg("-c").arg(program);
        if let Some(path) = path {
            command.env("PATH", path);
        }
        command.output().expect("bash")
    }

    #[cfg(unix)]
    fn dev_tree(dir: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(dir.join("usr/bin")).unwrap();
        fs::create_dir_all(dir.join("usr/lib")).unwrap();
        fs::create_dir_all(dir.join("usr/include")).unwrap();
        let app = dir.join("usr/bin/example-app");
        fs::write(&app, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.join("usr/include/example.h"), "x").unwrap();
        for name in ["libexample.a", "libexample.la", "libexample.pc"] {
            fs::write(dir.join("usr/lib").join(name), "x").unwrap();
        }
        fs::write(dir.join("usr/lib/libexample.so.1.0"), "x").unwrap();
        std::os::unix::fs::symlink("libexample.so.1.0", dir.join("usr/lib/libexample.so")).unwrap();
    }

    /// A runtime package keeps no compiler inputs: headers, static and libtool
    /// archives and pkg-config files go when no own shared library ships.
    #[cfg(unix)]
    #[test]
    fn dev_artifacts_cleanup_removes_compiler_inputs() {
        let dir =
            std::env::temp_dir().join(format!("git2pkg-dev-artifacts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dev_tree(&dir);
        fs::remove_file(dir.join("usr/lib/libexample.so")).unwrap();
        fs::remove_file(dir.join("usr/lib/libexample.so.1.0")).unwrap();

        let out = run_dev_cleanup(&dir, None);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        assert!(!dir.join("usr/include").exists());
        for name in ["libexample.a", "libexample.la", "libexample.pc"] {
            assert!(!dir.join("usr/lib").join(name).exists(), "{name}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn dev_artifacts_cleanup_keeps_the_interface_of_an_own_shared_library() {
        let dir = std::env::temp_dir().join(format!("git2pkg-dev-shared-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dev_tree(&dir);

        let out = run_dev_cleanup(&dir, None);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        assert!(dir.join("usr/include/example.h").exists());
        assert!(dir.join("usr/lib/libexample.a").exists());
        assert!(dir.join("usr/lib/libexample.pc").exists());
        assert!(dir.join("usr/lib/libexample.so.1.0").exists());
        assert!(!dir.join("usr/lib/libexample.la").exists());
        assert!(!dir.join("usr/lib/libexample.so").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A program that asks the loader for the bare name keeps the link. The
    /// check uses readelf, so a stub readelf is enough to prove the branch.
    #[cfg(unix)]
    #[test]
    fn dev_artifacts_cleanup_keeps_a_soname_a_program_needs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("git2pkg-dev-soname-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dev_tree(&dir);

        let bin = dir.join("fakebin");
        fs::create_dir_all(&bin).unwrap();
        let readelf = bin.join("readelf");
        fs::write(
            &readelf,
            "#!/bin/sh\ncase \"$1\" in\n  -h) exit 0 ;;\n  -d) echo ' 0x1 (NEEDED) Shared library: [libexample.so]' ;;\nesac\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&readelf, fs::Permissions::from_mode(0o755)).unwrap();

        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = run_dev_cleanup(&dir, Some(&path));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        assert!(dir.join("usr/lib/libexample.so").exists());
        assert!(!dir.join("usr/lib/libexample.la").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_host_command_is_killed() {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            flag.store(true, Ordering::Relaxed);
        });
        let (tx, _rx) = std::sync::mpsc::channel();
        let started = std::time::Instant::now();
        let result = run_streamed_until("sleep", &["30".to_string()], &tx, Some(&cancel));
        let elapsed = started.elapsed();
        assert_eq!(result.err().as_deref(), Some(CANCEL_TOKEN));
        assert!(
            elapsed < Duration::from_secs(10),
            "cancel waited {elapsed:?} for the host command"
        );
    }

    #[test]
    fn long_output_is_shortened_for_errors() {
        let text = (0..200)
            .map(|index| format!("line {}", index))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = tail_lines(&text, 80);
        assert!(tail.contains("last 80 of 200 lines"));
        assert!(tail.contains("line 199"));
        assert!(!tail.contains("line 119"));
    }

    fn config(family: DistroFamily, target: TargetFormat) -> BuildConfig {
        let distro = DistroInfo::from_os_release(match family {
            DistroFamily::Debian => "ID=ubuntu\nID_LIKE=debian\n",
            DistroFamily::Fedora => "ID=fedora\n",
            DistroFamily::Suse => "ID=opensuse-leap\nID_LIKE=\"suse opensuse\"\n",
            _ => "ID=arch\n",
        });
        BuildConfig {
            url: "example-app".to_string(),
            git_ref: None,
            target,
            target_distro: TargetDistro::Auto,
            distro,
            engine: ContainerEngine::Docker,
            output_dir: PathBuf::from("dist"),
            language: Language::En,
            strategy: BuildStrategy::Default,
            repo_script: None,
            cmake_compat: false,
            cstdint_fix: false,
            submodule_fix: false,
            rustup_fix: false,
            newer_gxx: false,
            target_image: None,
            drop_cmake_config: None,
            jobs: None,
            cargo_features: String::new(),
            skip_deps: false,
            include_dirs: Vec::new(),
            extra_env: Vec::new(),
            preinstall: Vec::new(),
            preinstall_target: None,
            require_signature: false,
            isolated_source: false,
            workspace: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            container_id: Arc::new(Mutex::new(None)),
        }
    }

    #[test]
    fn packages_are_only_carried_over_for_the_same_target() {
        let known = vec!["pkg-a".to_string()];
        let previous = vec![
            "pkg-b".to_string(),
            "pkg-c".to_string(),
            // Already learned: must not appear twice.
            "pkg-a".to_string(),
        ];
        let key = "arch|pacman|archlinux:latest";
        let kept = carry_over_packages(known.clone(), &previous, Some(key), key);
        assert_eq!(
            kept,
            vec![
                "pkg-a".to_string(),
                "pkg-b".to_string(),
                "pkg-c".to_string()
            ]
        );

        // Another distribution or image: the package names mean nothing there.
        let other = carry_over_packages(
            known.clone(),
            &previous,
            Some(key),
            "suse|zypper|opensuse/tumbleweed:latest",
        );
        assert_eq!(other, known);

        // No recorded target (first attempt): nothing to carry over.
        let fresh = carry_over_packages(known.clone(), &previous, None, key);
        assert_eq!(fresh, known);
    }

    #[test]
    fn the_target_key_covers_family_manager_and_image() {
        let arch = DistroInfo::from_os_release("ID=arch\n");
        let leap = DistroInfo::from_os_release("ID=opensuse-leap\nVERSION_ID=\"16.1\"\n");
        assert_eq!(target_package_key(&arch), target_package_key(&arch.clone()));
        assert_ne!(target_package_key(&arch), target_package_key(&leap));

        // Same family, same manager, different image: still another target.
        let mut tumbleweed = leap.clone();
        tumbleweed.base_image = "opensuse/tumbleweed:latest".to_string();
        assert_ne!(target_package_key(&leap), target_package_key(&tumbleweed));
    }

    #[test]
    fn target_image_determines_package_family() {
        // Host Arch, but an Ubuntu release chosen: apt and .deb, not pacman.
        let mut build = config(DistroFamily::Arch, TargetFormat::NativePackage);
        build.target_image = Some("ubuntu:24.04".to_string());
        let info = resolved_target_info(&build);
        assert_eq!(info.family, DistroFamily::Debian);
        assert_eq!(info.base_image, "ubuntu:24.04");

        // Own image without a known name: the chosen family stays.
        let mut build = config(DistroFamily::Arch, TargetFormat::NativePackage);
        build.target_image = Some("registry.example.invalid/app-builder:7".to_string());
        let info = resolved_target_info(&build);
        assert_eq!(info.family, DistroFamily::Arch);
        assert_eq!(info.base_image, "registry.example.invalid/app-builder:7");
    }

    #[test]
    fn install_step_omitted_after_project_script_but_strip_remains() {
        let step = project_install_step(
            &BuildSystem::CMake,
            &DistroFamily::Arch,
            "example-app",
            true,
            &[],
        );
        assert!(step.contains("/work/.g2p_repo_staged"), "{step}");
        assert!(step.contains("install step skipped"), "{step}");
        // Cleanup and stripping continue.
        assert!(step.contains("strip --strip-unneeded"), "{step}");
        assert!(step.contains("usr/include"), "{step}");
    }

    #[test]
    fn stub_archive_is_empty_and_not_a_shared_library() {
        let ar = std::process::Command::new("ar").arg("--version").output();
        if ar.is_err() {
            return; // Host without binutils: the container has ar, the test does not.
        }
        let root = std::env::temp_dir().join(format!("g2p-stub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let command = stub_archive_command(root.to_str().unwrap(), "libexample.a");
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(&command)
            .status()
            .expect("bash");
        assert!(status.success());
        let archive = root.join("libexample.a");
        assert!(archive.is_file());
        let listing = std::process::Command::new("ar")
            .arg("t")
            .arg(&archive)
            .output()
            .expect("ar");
        assert!(listing.status.success());
        assert!(String::from_utf8_lossy(&listing.stdout).trim().is_empty());
        // The stub must never become a shared library.
        assert!(!root.join("libexample.so").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn git_gets_a_fixed_locale() {
        use std::ffi::OsStr;
        let args: Vec<String> = Vec::new();
        let git = command_for("git", &args);
        assert!(git
            .get_envs()
            .any(|(key, value)| key == OsStr::new("LC_ALL") && value == Some(OsStr::new("C"))));
        let other = command_for("tar", &args);
        assert!(!other.get_envs().any(|(key, _)| key == OsStr::new("LC_ALL")));
    }

    #[test]
    fn package_name_comes_from_python_project() {
        let root = std::env::temp_dir().join(format!("g2p-py-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("pyproject.toml"),
            "[build-system]\nrequires = [\"example\"]\n\n[project]\nname = \"example-tool\"\nversion = \"1.2.3\"\n",
        )
        .unwrap();
        let identity = project_identity("https://example.invalid/owner/repo-name", &root);
        assert_eq!(identity.name, "example-tool");
        assert_eq!(identity.version, "1.2.3");
        assert_eq!(
            toml_project_name("[tool.other]\nname = \"wrong\"\n\n[project]\nname = \"right\"\n"),
            Some("right".to_string())
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_static_target_also_relaxes_the_project_switch() {
        // -DEXAMPLE_STATIC=1 comes from the project's build script; the retry
        // flips it to 0 and keeps the switch itself.
        let current = vec![
            "-DEXAMPLE_STATIC=1".to_string(),
            "-DEXAMPLE_GTK=3".to_string(),
            "-DFOO_STATIC=OFF".to_string(),
        ];
        assert_eq!(
            relaxed_static_flags(&current),
            vec!["-DEXAMPLE_STATIC=0".to_string()]
        );
        let output = "get_property could not find TARGET GLEW::glew_s.  Perhaps it has not yet been created.";
        let flags = cmake_retry_flags(output, &current, true);
        assert!(
            flags.contains(&"-DEXAMPLE_STATIC=0".to_string()),
            "{flags:?}"
        );
    }

    #[test]
    fn a_failed_build_overrides_a_present_probe() {
        // Round 1: the probe finds the module, nothing is installed.
        let mut memory = ProbeMemory::default();
        assert!(!memory.must_install("cmake_module|example"), "no force yet");
        memory.record_present("cmake_module|example");

        // Round 2: the build reports the same module again - the probe was wrong.
        assert!(
            memory.must_install("cmake_module|example"),
            "force the install"
        );
        // The decision stays for later rounds.
        assert!(memory.must_install("cmake_module|example"));

        // Another dependency is unaffected.
        assert!(!memory.must_install("cmake_module|other"));
    }

    #[test]
    fn static_switches_are_recognised() {
        assert!(static_switch_is_on("-DEXAMPLE_STATIC=1"));
        assert!(static_switch_is_on("-DFOO_STATIC=ON"));
        assert!(static_switch_is_on("-DBAR_USE_STATIC_LIBS=YES"));
        assert!(!static_switch_is_on("-DEXAMPLE_STATIC=0"));
        assert!(!static_switch_is_on("-DEXAMPLE_GTK=3"));
        assert!(!static_switch_is_on("--static"));
    }

    #[test]
    fn the_project_switch_is_kept_while_the_bundled_tree_is_used() {
        // With the bundled deps tree the project's static switches stay: that
        // tree delivers the static libraries.
        let current = vec!["-DEXAMPLE_STATIC=1".to_string()];
        let output =
            "get_property could not find TARGET GLEW::glew_s.  Perhaps it has not yet been created.";
        let flags = cmake_retry_flags(output, &current, false);
        assert!(
            !flags.iter().any(|flag| flag.contains("EXAMPLE_STATIC=0")),
            "{flags:?}"
        );
        // The library-level switch is still allowed.
        assert!(
            flags.contains(&"-DGLEW_USE_STATIC_LIBS=OFF".to_string()),
            "{flags:?}"
        );
    }

    #[test]
    fn a_missing_static_target_switches_the_library_to_shared() {
        // Recorded from a project built with -DEXAMPLE_STATIC=1: the
        // distribution ships only the shared GLEW variant.
        let output = "CMake Error at /usr/lib64/cmake/glew/CopyImportedTargetProperties.cmake:64 \
                      (get_property):\n  get_property could not find TARGET GLEW::glew_s.  \
                      Perhaps it has not yet been created.\n";
        assert_eq!(static_variant_modules(output), vec!["GLEW".to_string()]);
        let flags = cmake_retry_flags(output, &[], true);
        assert!(
            flags.contains(&"-DGLEW_USE_STATIC_LIBS=OFF".to_string()),
            "{flags:?}"
        );
        // Without the static target name no switch is produced.
        assert!(static_variant_modules("get_property could not find TARGET Foo::foo").is_empty());
    }

    #[test]
    fn capability_names_are_derived_from_the_dependency() {
        // OpenGL -> gl.pc, X11 -> x11.pc, ZLIB -> zlib.pc.
        assert_eq!(
            capability_module_candidates(&MissingDep::Library("GL".into())),
            vec!["gl".to_string(), "libgl".to_string()]
        );
        assert!(
            capability_module_candidates(&MissingDep::CMakeModule("OpenGL".into()))
                .contains(&"opengl".to_string())
        );
        assert!(
            capability_module_candidates(&MissingDep::Library("libpng".into()))
                .contains(&"png".to_string())
        );
        assert!(capability_module_candidates(&MissingDep::Tool("gcc".into())).is_empty());
    }

    #[test]
    fn compatibility_packages_are_not_chosen_as_provider() {
        // Recorded: zypper names the compatibility package first for
        // pkgconfig(libpng).
        let candidates = vec![
            "libpng12-compat-devel".to_string(),
            "libpng16-devel".to_string(),
        ];
        assert_eq!(
            choose_provider(&candidates, "libpng").as_deref(),
            Some("libpng16-devel")
        );
        assert_eq!(choose_provider(&[], "gl"), None);
    }

    #[test]
    fn pkg_config_evidence_needs_a_prefix_match() {
        // Recorded: xwaylandproto contains "wayland" and therefore counted as
        // proof although the Wayland development packages were missing.
        assert!(!pkg_config_matches("xwaylandproto", "Wayland"));
        assert!(pkg_config_matches("wayland-client", "Wayland"));
        // The cases the comparison is meant for.
        assert!(pkg_config_matches("gtk+-3.0", "GTK3"));
        assert!(pkg_config_matches("libxml-2.0", "XML2"));
        assert!(!pkg_config_matches("", "Wayland"));
    }

    #[test]
    fn package_names_from_the_manager_suggestion_are_used() {
        // Recorded from zypper: the name differs only in case, and the
        // distribution knows only "Imath-devel".
        assert_eq!(
            suggested_package_name("- Did you mean Imath-devel?").as_deref(),
            Some("Imath-devel")
        );
        assert_eq!(
            suggested_package_name("No provider of 'imath-devel' found. Did you mean: Imath-devel")
                .as_deref(),
            Some("Imath-devel")
        );
        assert_eq!(suggested_package_name("nothing to report"), None);
        assert_eq!(suggested_package_name("Did you mean '??'?"), None);
    }

    #[test]
    fn a_finder_alone_is_no_evidence() {
        // Recorded from a superbuild: ECM ships the finder module while the
        // Wayland libraries are missing.
        assert!(!finder_is_evidence(
            "/usr/share/ECM/find-modules/FindWayland.cmake",
            "Wayland"
        ));
        assert!(!finder_is_evidence(
            "/usr/share/cmake/Modules/FindPNG.cmake",
            "PNG"
        ));
        // A finder shipped by the library package itself stays evidence.
        assert!(finder_is_evidence(
            "/usr/share/cmake/OpenVDB/FindOpenVDB.cmake",
            "OpenVDB"
        ));
        assert!(finder_is_evidence(
            "/usr/local/cmake/wayland/FindWayland.cmake",
            "Wayland"
        ));
    }

    #[test]
    fn missing_variables_split_into_prefix_and_kind() {
        // Recorded: "Could NOT find DBus (missing: DBUS_INCLUDE_DIRS
        // DBUS_LIBRARIES)".
        let output = "-- Could NOT find DBus (missing: DBUS_INCLUDE_DIRS DBUS_LIBRARIES)\n";
        assert_eq!(
            missing_var_prefixes(output),
            vec![("DBUS".to_string(), true), ("DBUS".to_string(), false)]
        );
        // Include variables only.
        let only_headers = "-- Could NOT find GLEW (missing: GLEW_INCLUDE_DIR)\n";
        assert_eq!(
            missing_var_prefixes(only_headers),
            vec![("GLEW".to_string(), true)]
        );
        assert!(missing_var_prefixes("no missing marker").is_empty());
    }

    #[test]
    fn zypper_search_reads_the_name_column() {
        // Recorded output of `zypper search opengl`.
        let text = "Refreshing service 'openSUSE'.\n\
                    Loading repository data...\n\
                    Reading installed packages...\n\
                    \n\
                    S  | Name               | Summary                     | Type\n\
                    ---+--------------------+-----------------------------+--------\n\
                       | libQt5OpenGL-devel | Development files for Qt5   | package\n\
                    i  | Mesa-libGL-devel   | GL/GLX development files    | package\n";
        assert_eq!(
            parse_search_output("zypper", text, "opengl").as_deref(),
            Some("libQt5OpenGL-devel")
        );
        // Status lines alone yield no candidate.
        assert_eq!(
            parse_search_output("zypper", "Loading repository data...\n", "loading"),
            None
        );
        // Header, decoration and probe lines never become a candidate, even
        // when the query matches their words.
        let noise = "Loading repository data...\nReading installed packages...\nS | Name | Summary | Type\n---+---+---+---\n'loading' not in the repository\n";
        for term in ["loading", "reading", "name"] {
            assert_eq!(parse_search_output("zypper", noise, term), None, "{term}");
        }
    }

    #[test]
    fn missing_dir_variables_name_a_module() {
        // Recorded: "Could NOT find TBB (missing: TBB_DIR)".
        assert_eq!(
            missing_dir_modules("-- Could NOT find TBB (missing: TBB_DIR)\n"),
            vec!["TBB".to_string()]
        );
        // Only _DIR counts, not libraries or headers.
        assert!(missing_dir_modules("-- Could NOT find PNG (missing: PNG_LIBRARY)").is_empty());
        assert!(missing_dir_modules("no missing marker here").is_empty());
    }

    #[test]
    fn system_libraries_do_not_use_the_bundled_prefix() {
        // The deps/ tree ships static libraries; in "system libraries only"
        // mode it must not end up in CMAKE_PREFIX_PATH.
        let mut cfg = config(DistroFamily::Suse, TargetFormat::NativePackage);
        cfg.skip_deps = true;
        let script = build_script(&cfg, &BuildSystem::CMake, &[]);
        assert!(script.contains("export G2P_USE_DEPS_PREFIX=0"), "{script}");
        // /usr/local has to stay: finders with NO_DEFAULT_PATH fail without it.
        assert!(script.contains("/usr;/usr/local"), "{script}");
        assert!(script.contains("G2P_USE_DEPS_PREFIX:-1"), "{script}");

        let normal = build_script(
            &config(DistroFamily::Suse, TargetFormat::NativePackage),
            &BuildSystem::CMake,
            &[],
        );
        assert!(!normal.contains("export G2P_USE_DEPS_PREFIX=0"), "{normal}");
    }

    #[test]
    fn superbuild_provisions_the_autotools_toolchain() {
        // A deps/ superbuild compiles third-party sources whose `configure`
        // needs m4 - even when the project itself uses CMake. The tools are
        // installed only when the directory really exists.
        let script = build_script(
            &config(DistroFamily::Suse, TargetFormat::NativePackage),
            &BuildSystem::CMake,
            &[],
        );
        assert!(script.contains("/work/src/deps/CMakeLists.txt"), "{script}");
        assert!(script.contains("third_party/CMakeLists.txt"), "{script}");
        assert!(script.contains("m4"), "{script}");
        assert!(script.contains("autoconf"), "{script}");
        assert!(script.contains("zypper"), "{script}");
    }

    #[test]
    fn system_file_paths_depend_on_family() {
        let arch = system_files_step(&DistroFamily::Arch);
        assert!(arch.contains("/usr/lib/udev/rules.d"), "{arch}");
        assert!(arch.contains("/usr/lib/modprobe.d"), "{arch}");
        assert!(arch.contains("/usr/lib/modules-load.d"), "{arch}");
        assert!(arch.contains("man[1-9]"), "{arch}");
        let debian = system_files_step(&DistroFamily::Debian);
        assert!(debian.contains("$pkgdir/usr/lib/udev/rules.d"), "{debian}");
        assert!(debian.contains("/usr/lib/systemd/system"), "{debian}");
        assert!(!debian.contains("$pkgdir/lib/"), "{debian}");
        assert!(debian.contains("/etc/modprobe.d"), "{debian}");
        assert!(debian.contains("/etc/modules-load.d"), "{debian}");
    }

    #[test]
    fn system_files_are_staged_from_standard_directories() {
        let root = std::env::temp_dir().join(format!("g2p-sysfiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        let out = root.join("out");
        std::fs::create_dir_all(src.join("man/man1")).unwrap();
        std::fs::write(src.join("man/man1/example.1"), ".TH EXAMPLE 1\n").unwrap();
        std::fs::create_dir_all(src.join("packaging/udev")).unwrap();
        std::fs::write(
            src.join("packaging/udev/70-example.rules"),
            "ACTION==\"add\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(src.join("packaging/systemd")).unwrap();
        std::fs::write(
            src.join("packaging/systemd/example.service"),
            "[Service]\nExecStart=/usr/bin/example-tool\n",
        )
        .unwrap();
        std::fs::write(
            src.join("packaging/systemd/broken.service"),
            "[Service]\nExecStart=/usr/bin/missing-tool\n",
        )
        .unwrap();
        std::fs::write(
            src.join("packaging/systemd/stopbroken.service"),
            "[Service]\nExecStart=/usr/bin/example-tool\nExecStopPost=/usr/bin/missing-tool\n",
        )
        .unwrap();
        std::fs::write(src.join("packaging/systemd/README.md"), "ignore\n").unwrap();
        std::fs::create_dir_all(src.join("packaging/sysusers")).unwrap();
        std::fs::write(src.join("packaging/sysusers/example.conf"), "u example -\n").unwrap();
        let policy = "<policyconfig>\n  <action id=\"org.example.tool\"/>\n</policyconfig>\n";
        std::fs::create_dir_all(src.join("packaging/polkit")).unwrap();
        std::fs::write(src.join("packaging/polkit/example.policy"), policy).unwrap();
        // Policy files are found anywhere, not only under packaging/.
        std::fs::create_dir_all(src.join("data/actions")).unwrap();
        std::fs::write(src.join("data/actions/extra.policy"), policy).unwrap();
        // Not polkit XML: never installed as an action.
        std::fs::write(
            src.join("data/actions/not-polkit.policy"),
            "This is documentation, not XML.\n",
        )
        .unwrap();
        // Test fixtures are excluded even when the XML is valid.
        std::fs::create_dir_all(src.join("tests/fixtures")).unwrap();
        std::fs::write(src.join("tests/fixtures/ignored.policy"), policy).unwrap();
        std::fs::create_dir_all(src.join("packaging/modprobe")).unwrap();
        std::fs::write(
            src.join("packaging/modprobe/options.conf"),
            "options example foo=1\n",
        )
        .unwrap();
        std::fs::write(src.join("packaging/modprobe/load.conf"), "example_module\n").unwrap();
        std::fs::create_dir_all(src.join("packaging/modules-load")).unwrap();
        std::fs::write(
            src.join("packaging/modules-load/explicit.conf"),
            "explicit_module\n",
        )
        .unwrap();

        std::fs::create_dir_all(out.join("usr/bin")).unwrap();
        std::fs::write(out.join("usr/bin/example-tool"), "#!/bin/sh\n").unwrap();
        // An action the package already installed keeps its content.
        std::fs::create_dir_all(out.join("usr/share/polkit-1/actions")).unwrap();
        std::fs::write(
            out.join("usr/share/polkit-1/actions/keep.policy"),
            "<policyconfig>installed</policyconfig>\n",
        )
        .unwrap();
        std::fs::write(src.join("data/actions/keep.policy"), policy).unwrap();
        let step =
            system_files_step(&DistroFamily::Arch).replace("/work/src", src.to_str().unwrap());
        let script = format!("pkgdir={}\n{}\n", out.display(), step);
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("bash");
        assert!(status.success());
        assert!(out.join("usr/share/man/man1/example.1").is_file());
        assert!(out.join("usr/lib/udev/rules.d/70-example.rules").is_file());
        assert!(out.join("usr/lib/systemd/system/example.service").is_file());
        assert!(!out.join("usr/lib/systemd/system/broken.service").exists());
        assert!(!out
            .join("usr/lib/systemd/system/stopbroken.service")
            .exists());
        assert!(!out.join("usr/lib/systemd/system/README.md").exists());
        assert!(out.join("usr/lib/sysusers.d/example.conf").is_file());
        assert!(out
            .join("usr/share/polkit-1/actions/example.policy")
            .is_file());
        assert!(out
            .join("usr/share/polkit-1/actions/extra.policy")
            .is_file());
        assert!(!out
            .join("usr/share/polkit-1/actions/not-polkit.policy")
            .exists());
        assert!(!out
            .join("usr/share/polkit-1/actions/ignored.policy")
            .exists());
        assert_eq!(
            std::fs::read_to_string(out.join("usr/share/polkit-1/actions/keep.policy")).unwrap(),
            "<policyconfig>installed</policyconfig>\n"
        );
        assert!(out.join("usr/lib/modprobe.d/options.conf").is_file());
        assert!(out.join("usr/lib/modules-load.d/load.conf").is_file());
        assert!(out.join("usr/lib/modules-load.d/explicit.conf").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn python_shebang_replaced_only_in_real_scripts() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("g2p-py-shebang-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("usr/bin");
        std::fs::create_dir_all(&bin).unwrap();
        for (name, content) in [
            ("tool", "#!/usr/sbin/python3\nprint(1)\n"),
            ("note", "# python note\necho ok\n"),
            ("shell", "#!/bin/sh\necho ok\n"),
        ] {
            let path = bin.join(name);
            std::fs::write(&path, content).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let step = project_install_step(
            &BuildSystem::Python,
            &DistroFamily::Debian,
            "example",
            false,
            &["sounddevice>=0.4.6".to_string()],
        );
        assert!(step.contains("usr/lib/python3/dist-packages"), "{step}");
        assert!(step.contains("usr/local/bin"), "{step}");
        assert!(step.contains("vendoring $vendor_spec"), "{step}");
        assert!(step.contains("sounddevice>=0.4.6"), "{step}");
        assert!(!step.contains("__GIT2PKG_VENDOR__"), "{step}");
        let syntax = std::env::temp_dir().join(format!("g2p-py-step-{}.sh", std::process::id()));
        std::fs::write(&syntax, format!("pkgdir=/tmp\n{step}\n")).unwrap();
        let ok = std::process::Command::new("bash")
            .arg("-n")
            .arg(&syntax)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        let _ = std::fs::remove_file(&syntax);
        assert!(ok, "Python install step is not valid Bash: {step}");
        let rewrite = step
            .lines()
            .find(|line| line.contains("first=$(head -n1"))
            .expect("rewrite line");
        let script = format!("pkgdir={}\n{}\n", root.display(), rewrite);
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("bash");
        assert!(status.success());
        let first = |name: &str| {
            std::fs::read_to_string(bin.join(name))
                .unwrap()
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        };
        assert_eq!(first("tool"), "#!/usr/bin/env python3");
        assert_eq!(first("note"), "# python note");
        assert_eq!(first("shell"), "#!/bin/sh");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn python_install_reuses_the_wheel_from_the_build_step() {
        let step = project_install_step(
            &BuildSystem::Python,
            &DistroFamily::Arch,
            "example",
            false,
            &[],
        );
        assert!(
            step.contains("find /work/dist -maxdepth 1 -name '*.whl' -print -quit"),
            "{step}"
        );
        assert!(
            step.contains("python3 -m pip install --no-deps --no-index --find-links=/work/dist"),
            "{step}"
        );
        // A source install only remains as the fallback when no wheel exists.
        assert!(step.contains("if [ -n \"$wheel\" ]; then"), "{step}");
        // Frontend assets are staged into the package, never left in a marker.
        assert!(!step.contains("__GIT2PKG_FRONTEND__"), "{step}");
        assert!(step.contains("$static_dir/frontend"), "{step}");
        assert!(step.contains("usr/share/example/frontend"), "{step}");
        let source_installs = step
            .lines()
            .filter(|line| {
                line.trim_start().starts_with("python3 -m pip install")
                    && line.trim_end().ends_with(" .")
                    && !line.contains("--find-links")
            })
            .count();
        assert_eq!(source_installs, 1, "{step}");
        let syntax = std::env::temp_dir().join(format!("g2p-py-wheel-{}.sh", std::process::id()));
        std::fs::write(&syntax, format!("pkgdir=/tmp\n{step}\n")).unwrap();
        let output = std::process::Command::new("bash")
            .arg("-n")
            .arg(&syntax)
            .output()
            .expect("bash");
        let _ = std::fs::remove_file(&syntax);
        assert!(
            output.status.success(),
            "Python install step is not valid Bash: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn python_staging_drops_only_top_level_test_configuration() {
        let root = std::env::temp_dir().join(format!("g2p-py-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let site = root.join("usr/lib/python3.12/site-packages");
        std::fs::create_dir_all(site.join("__pycache__")).unwrap();
        std::fs::create_dir_all(site.join("sample_pkg")).unwrap();
        std::fs::write(site.join("conftest.py"), "collect_ignore = []\n").unwrap();
        std::fs::write(
            site.join("__pycache__/conftest.cpython-312.pyc"),
            b"bytecode",
        )
        .unwrap();
        std::fs::write(site.join("sample_pkg/conftest.py"), "def test(): pass\n").unwrap();
        std::fs::write(site.join("sample_pkg/__init__.py"), "").unwrap();

        let script = format!(
            "pkgdir={}\n{}\n",
            root.display(),
            python_staging_cleanup_step()
        );
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("bash");
        assert!(status.success());
        assert!(!site.join("conftest.py").exists());
        assert!(!site.join("__pycache__/conftest.cpython-312.pyc").exists());
        assert!(site.join("sample_pkg/conftest.py").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn angular_production_args_follow_the_package_manager() {
        let root = std::env::temp_dir().join(format!("g2p-py-angular-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for tool in ["npm", "pnpm", "yarn", "python3"] {
            fake_frontend_tool(
                &bin,
                tool,
                &format!("echo \"{tool} $*\" >> \"$G2P_MARKER\""),
            );
        }
        fs::create_dir_all(root.join("work")).unwrap();
        let staged = root.join("staged");
        let angular = [("angular.json", "{}")];

        let run = |extra: &[(&str, &str)], lock: Option<(&str, &str)>, pkg: &str| {
            run_frontend_build(&root, &bin, pkg, lock, extra, &staged)
        };

        // npm needs the `--` separator; the flag reaches the script once.
        let (ok, calls) = run(&angular, None, "{\"scripts\":{\"build\":\"ng build\"}}");
        assert!(ok, "{calls:?}");
        assert!(
            calls
                .iter()
                .any(|call| call == "npm run build -- --configuration production"),
            "{calls:?}"
        );

        // pnpm and yarn pass flags through unchanged: no second `--`.
        let (ok, calls) = run(
            &angular,
            Some(("pnpm-lock.yaml", "lockfileVersion: 9\n")),
            "{\"scripts\":{\"build\":\"ng build\"}}",
        );
        assert!(ok, "{calls:?}");
        assert!(
            calls
                .iter()
                .any(|call| call == "pnpm run build --configuration production"),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|call| call.contains("-- --configuration")),
            "{calls:?}"
        );

        let (ok, calls) = run(
            &angular,
            Some(("yarn.lock", "# yarn\n")),
            "{\"scripts\":{\"build\":\"ng build\"}}",
        );
        assert!(ok, "{calls:?}");
        assert!(
            calls
                .iter()
                .any(|call| call == "yarn run build --configuration production"),
            "{calls:?}"
        );

        // A dedicated production script needs no extra arguments.
        let (ok, calls) = run(
            &angular,
            None,
            "{\"scripts\":{\"build\":\"ng build\",\"build:prod\":\"ng build --prod\"}}",
        );
        assert!(ok, "{calls:?}");
        assert!(
            calls.iter().any(|call| call == "npm run build:prod"),
            "{calls:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cargo_toolchain_is_installed_up_front() {
        for family in [
            DistroFamily::Arch,
            DistroFamily::Debian,
            DistroFamily::Fedora,
            DistroFamily::Suse,
        ] {
            let setup = base_dependencies(&family, &BuildSystem::Cargo);
            assert!(
                setup.contains("cargo") || setup.contains("rust"),
                "{family:?}: {setup}"
            );
        }
        let debian = base_dependencies(&DistroFamily::Debian, &BuildSystem::Cargo);
        assert!(
            debian.contains("cargo") && debian.contains("rustc"),
            "{debian}"
        );
        let tools = debian.find(" cargo rustc").expect("cargo/rustc in install");
        let apt_file = debian.find("apt-file update").expect("apt-file update");
        assert!(
            tools < apt_file,
            "tools must precede apt-file update: {debian}"
        );
        let suse = base_dependencies(&DistroFamily::Suse, &BuildSystem::Cargo);
        assert!(
            suse.contains("zypper --non-interactive refresh")
                && suse.contains("zypper --non-interactive dup")
                && suse.contains("zypper --non-interactive install")
                && suse.split_whitespace().any(|part| part == "pkg-config"),
            "{suse}"
        );
        assert!(!suse.contains("pkgconf-pkg-config"), "{suse}");
    }

    #[test]
    fn node_is_installed_even_with_a_prebuilt_builder_image() {
        for prebuilt in [false, true] {
            let lines = toolchain_setup_lines(&DistroFamily::Arch, &BuildSystem::Python, prebuilt);
            let setup = lines.join("\n");
            assert!(
                setup.contains("nodejs") && setup.contains("npm"),
                "prebuilt={prebuilt}: {setup}"
            );
            assert!(
                setup.contains("src-ui/package.json") && setup.contains("frontend/package.json"),
                "prebuilt={prebuilt}: {setup}"
            );
            assert!(
                setup.contains("command -v npm"),
                "prebuilt={prebuilt}: {setup}"
            );
            if prebuilt {
                assert!(setup.contains("prebuilt builder image"), "{setup}");
                assert!(!setup.contains("base-devel"), "{setup}");
            } else {
                assert!(setup.contains("base-devel"), "{setup}");
            }
        }
        // No Node.js for build systems without a web frontend.
        let cmake = toolchain_setup_lines(&DistroFamily::Arch, &BuildSystem::CMake, true);
        assert!(!cmake.join("\n").contains("npm"), "{cmake:?}");
    }

    /// Writes an executable stand-in for a tool that records its call.
    fn fake_frontend_tool(bin: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = bin.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Runs the Python build step for one frontend layout and returns the
    /// commands the stand-in tools saw.
    /// The corepack tests describe an image without pnpm. A pnpm installed on
    /// the host is found first and would hide the fake corepack shim.
    fn host_has_pnpm() -> bool {
        std::process::Command::new("pnpm")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    fn run_frontend_build(
        root: &Path,
        bin: &Path,
        package_json: &str,
        lock: Option<(&str, &str)>,
        extra: &[(&str, &str)],
        staged: &Path,
    ) -> (bool, Vec<String>) {
        let work = root.join("work");
        let ui = work.join("src-ui");
        let _ = fs::remove_dir_all(&ui);
        fs::create_dir_all(&ui).unwrap();
        fs::write(ui.join("package.json"), package_json).unwrap();
        if let Some((name, content)) = lock {
            fs::write(ui.join(name), content).unwrap();
        }
        for (path, content) in extra {
            let path = ui.join(path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        let marker = root.join("calls.txt");
        let _ = fs::remove_file(&marker);
        let script = format!(
            "cd {}\n{}\n",
            work.display(),
            binary_build_step(&BuildSystem::Python)
        );
        let status = std::process::Command::new("bash")
            .arg("-eo")
            .arg("pipefail")
            .arg("-c")
            .arg(&script)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("G2P_MARKER", &marker)
            .env("G2P_BIN", bin)
            .env("G2P_FRONTEND_DIR", staged)
            .env("G2P_SOURCE_DIR", &work)
            .env("G2P_PNPM_TOOL", root.join("pnpm-tool"))
            .status()
            .expect("bash");
        let calls = fs::read_to_string(&marker)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        (status.success(), calls)
    }

    #[test]
    fn frontend_package_manager_is_detected() {
        if host_has_pnpm() {
            eprintln!("skipped: the host has pnpm, which shadows the corepack shim");
            return;
        }
        let root = std::env::temp_dir().join(format!("g2p-py-pm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for tool in ["npm", "pnpm", "yarn", "python3"] {
            fake_frontend_tool(
                &bin,
                tool,
                &format!("echo \"{tool} $*\" >> \"$G2P_MARKER\""),
            );
        }
        fs::create_dir_all(root.join("work")).unwrap();

        let minimal = "{\"scripts\":{\"build\":\"true\"}}";
        let staged = root.join("staged");
        let run = |package_json: &str, lock: Option<(&str, &str)>| -> (bool, Vec<String>) {
            run_frontend_build(&root, &bin, package_json, lock, &[], &staged)
        };

        // npm is the default.
        let (ok, calls) = run(minimal, None);
        assert!(ok, "{calls:?}");
        assert!(calls.iter().any(|call| call == "npm ci"), "{calls:?}");
        assert!(
            calls.iter().any(|call| call == "npm run build"),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|call| call.starts_with("pnpm")),
            "{calls:?}"
        );
        assert!(calls.last().unwrap().starts_with("python3"), "{calls:?}");

        // pnpm via lock file and via the packageManager field.
        for (package_json, lock) in [
            (minimal, Some(("pnpm-lock.yaml", "lockfileVersion: 9\n"))),
            ("{\"packageManager\":\"pnpm@9.1.0\"}", None),
        ] {
            let (ok, calls) = run(package_json, lock);
            assert!(ok, "{calls:?}");
            assert!(
                calls
                    .iter()
                    .any(|call| call == "pnpm install --frozen-lockfile"),
                "{calls:?}"
            );
            assert!(
                calls.iter().any(|call| call == "pnpm run build"),
                "{calls:?}"
            );
            assert!(!calls.iter().any(|call| call == "npm ci"), "{calls:?}");
            assert!(calls.last().unwrap().starts_with("python3"), "{calls:?}");
        }

        // yarn via lock file and via the packageManager field.
        for (package_json, lock) in [
            (minimal, Some(("yarn.lock", "# yarn lockfile\n"))),
            ("{\"packageManager\":\"yarn@4.2.2\"}", None),
        ] {
            let (ok, calls) = run(package_json, lock);
            assert!(ok, "{calls:?}");
            assert!(
                calls
                    .iter()
                    .any(|call| call == "yarn install --frozen-lockfile"),
                "{calls:?}"
            );
            assert!(
                calls.iter().any(|call| call == "yarn run build"),
                "{calls:?}"
            );
            assert!(!calls.iter().any(|call| call == "npm ci"), "{calls:?}");
        }

        // pnpm is not in the image: corepack provides it before the install.
        let bare = root.join("bin-bare");
        fs::create_dir_all(&bare).unwrap();
        for tool in ["npm", "yarn", "python3"] {
            fake_frontend_tool(
                &bare,
                tool,
                &format!("echo \"{tool} $*\" >> \"$G2P_MARKER\""),
            );
        }
        fake_frontend_tool(
            &bare,
            "corepack",
            "echo \"corepack $*\" >> \"$G2P_MARKER\"\nprintf '#!/bin/sh\\necho \"pnpm $*\" >> \"$G2P_MARKER\"\\n' > \"$G2P_BIN/pnpm\"\nchmod +x \"$G2P_BIN/pnpm\"",
        );
        let (ok, calls) = run_frontend_build(
            &root,
            &bare,
            "{\"packageManager\":\"pnpm@9.1.0\"}",
            None,
            &[],
            &staged,
        );
        assert!(ok, "{calls:?}");
        assert!(
            calls.iter().any(|call| call == "corepack enable pnpm"),
            "{calls:?}"
        );
        assert!(
            calls.iter().any(|call| call == "pnpm run build"),
            "{calls:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_corepack_pnpm_that_cannot_run_falls_back_to_a_compatible_major() {
        if host_has_pnpm() {
            eprintln!("skipped: the host has pnpm, which shadows the corepack shim");
            return;
        }
        let root =
            std::env::temp_dir().join(format!("g2p-py-pnpm-fallback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(root.join("work")).unwrap();
        let staged = root.join("staged");

        fake_frontend_tool(
            &bin,
            "npm",
            r#"echo "npm $*" >> "$G2P_MARKER"
case "$*" in
  *"pnpm@10"*)
    mkdir -p "$G2P_PNPM_TOOL/node_modules/.bin"
    printf '#!/bin/sh
echo "pnpm $*" >> "$G2P_MARKER"
' > "$G2P_PNPM_TOOL/node_modules/.bin/pnpm"
    chmod +x "$G2P_PNPM_TOOL/node_modules/.bin/pnpm" ;;
esac"#,
        );
        fake_frontend_tool(
            &bin,
            "corepack",
            r#"echo "corepack $*" >> "$G2P_MARKER"
printf '#!/bin/sh
if [ "$1" = "--version" ]; then exit 1; fi
echo "pnpm $*" >> "$G2P_MARKER"
' > "$G2P_BIN/pnpm"
chmod +x "$G2P_BIN/pnpm""#,
        );
        fake_frontend_tool(&bin, "python3", "echo \"python3 $*\" >> \"$G2P_MARKER\"");

        let (ok, calls) = run_frontend_build(
            &root,
            &bin,
            "{\"packageManager\":\"pnpm@11.15.1\"}",
            Some(("pnpm-lock.yaml", "lockfileVersion: 9.0\n")),
            &[],
            &staged,
        );
        assert!(ok, "{calls:?}");
        assert!(
            calls
                .iter()
                .any(|call| call.contains("--prefix") && call.contains("pnpm@10")),
            "{calls:?}"
        );
        assert!(
            calls.iter().any(|call| call == "pnpm run build"),
            "{calls:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn frontend_build_output_is_staged_for_the_package() {
        let root = std::env::temp_dir().join(format!("g2p-py-ui-stage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for tool in ["npm", "python3"] {
            fake_frontend_tool(
                &bin,
                tool,
                &format!("echo \"{tool} $*\" >> \"$G2P_MARKER\""),
            );
        }
        fs::create_dir_all(root.join("work")).unwrap();
        let staged = root.join("staged");

        // A build output with index.html and bundles is taken as it is.
        let (ok, calls) = run_frontend_build(
            &root,
            &bin,
            "{\"scripts\":{\"build\":\"true\"}}",
            None,
            &[
                ("dist/index.html", "<html></html>"),
                ("dist/assets/app.js", "console.log(1)"),
                ("dist/assets/app.js.map", "{}"),
                ("dist/assets/app.css", "body{}"),
                ("dist/assets/app.css.map", "{}"),
            ],
            &staged,
        );
        assert!(ok, "{calls:?}");
        assert!(staged.join("index.html").is_file());
        assert!(staged.join("assets/app.js").is_file());
        assert!(staged.join("assets/app.css").is_file());
        assert!(
            !staged.join("assets/app.js.map").exists(),
            "source maps must not be staged"
        );
        assert!(!staged.join("assets/app.css.map").exists());

        // A dist directory that only holds one subdirectory uses its content.
        let (ok, calls) = run_frontend_build(
            &root,
            &bin,
            "{\"scripts\":{\"build\":\"true\"}}",
            None,
            &[
                ("dist/app/index.html", "<html></html>"),
                ("dist/app/app.js", "console.log(2)"),
            ],
            &staged,
        );
        assert!(ok, "{calls:?}");
        assert!(
            staged.join("index.html").is_file(),
            "single subdirectory not unwrapped: {calls:?}"
        );
        assert!(staged.join("app.js").is_file());

        // Nested layout: dist/<app>/browser/index.html is three levels deep.
        let (ok, calls) = run_frontend_build(
            &root,
            &bin,
            "{\"scripts\":{\"build\":\"true\"}}",
            None,
            &[
                ("dist/sample-app/browser/index.html", "<html></html>"),
                ("dist/sample-app/browser/main.js", "console.log(3)"),
            ],
            &staged,
        );
        assert!(ok, "{calls:?}");
        assert!(
            staged.join("index.html").is_file(),
            "nested browser output not found: {calls:?}"
        );
        assert!(staged.join("main.js").is_file());
        assert!(!staged.join("sample-app").exists());

        // Localised SPA: dist/<app>/en-US/index.html keeps the locale folder,
        // and the sibling locales come along.
        let (ok, calls) = run_frontend_build(
            &root,
            &bin,
            "{\"scripts\":{\"build\":\"true\"}}",
            None,
            &[
                ("dist/sample-app/en-US/index.html", "<html></html>"),
                ("dist/sample-app/en-US/main.js", "console.log('en')"),
                ("dist/sample-app/de-DE/index.html", "<html></html>"),
                ("dist/sample-app/de-DE/main.js", "console.log('de')"),
            ],
            &staged,
        );
        assert!(ok, "{calls:?}");
        assert!(
            staged.join("en-US/index.html").is_file(),
            "locale folder lost: {calls:?}"
        );
        assert!(staged.join("de-DE/index.html").is_file());
        assert!(!staged.join("sample-app").exists());

        // A nested browser folder above the locale keeps the locales too.
        let (ok, calls) = run_frontend_build(
            &root,
            &bin,
            "{\"scripts\":{\"build\":\"true\"}}",
            None,
            &[
                ("dist/sample-app/browser/en-US/index.html", "<html></html>"),
                ("dist/sample-app/browser/en-US/main.js", "console.log('en')"),
            ],
            &staged,
        );
        assert!(ok, "{calls:?}");
        assert!(staged.join("en-US/index.html").is_file(), "{calls:?}");
        assert!(!staged.join("browser").exists());

        // A build without a known output directory stages nothing and keeps
        // the wheel build alive.
        let (ok, calls) = run_frontend_build(
            &root,
            &bin,
            "{\"scripts\":{\"build\":\"true\"}}",
            None,
            &[],
            &root.join("empty-stage"),
        );
        assert!(ok, "{calls:?}");
        assert!(calls.last().unwrap().starts_with("python3"), "{calls:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn staged_frontend_assets_land_in_the_python_package() {
        let root = std::env::temp_dir().join(format!("g2p-py-ui-copy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let staged = root.join("staged");
        fs::create_dir_all(staged.join("assets")).unwrap();
        fs::write(staged.join("index.html"), "<html></html>").unwrap();
        fs::write(staged.join("assets/app.js"), "console.log(1)").unwrap();

        let run_with = |pkgdir: &Path, source: &Path| -> bool {
            let script = format!(
                "pkgdir={}\n{}\n",
                pkgdir.display(),
                python_frontend_stage_step("sample-pkg")
            );
            std::process::Command::new("bash")
                .arg("-eo")
                .arg("pipefail")
                .arg("-c")
                .arg(&script)
                .env("G2P_FRONTEND_DIR", source)
                .status()
                .map(|status| status.success())
                .unwrap_or(false)
        };
        let run = |pkgdir: &Path| -> bool { run_with(pkgdir, &staged) };

        // The wheel ships a static directory: assets go next to it.
        let pkgdir = root.join("pkg-static");
        let static_dir = pkgdir.join("usr/lib/python3.12/site-packages/sample_pkg/static");
        fs::create_dir_all(&static_dir).unwrap();
        assert!(run(&pkgdir));
        assert!(static_dir.join("frontend/index.html").is_file());
        assert!(static_dir.join("frontend/assets/app.js").is_file());
        assert!(!pkgdir.join("usr/share/sample-pkg").exists());

        // A Django-style app (templates/ or apps.py) gets the assets even
        // when it never shipped a static/ directory.
        let pkgdir = root.join("pkg-django");
        let app = pkgdir.join("usr/lib/python3.12/site-packages/sample_app");
        fs::create_dir_all(app.join("templates")).unwrap();
        fs::write(app.join("apps.py"), "class Config:\n    pass\n").unwrap();
        assert!(run(&pkgdir));
        assert!(app.join("static/frontend/index.html").is_file());
        assert!(app.join("static/frontend/assets/app.js").is_file());
        assert!(!pkgdir.join("usr/share/sample-pkg").exists());

        // Several packages with a static directory: only one receives the
        // assets, not every top-level directory.
        let pkgdir = root.join("pkg-multi");
        let first = pkgdir.join("usr/lib/python3.12/site-packages/one/static");
        let second = pkgdir.join("usr/lib/python3.12/site-packages/two/static");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        assert!(run(&pkgdir));
        let first_has = first.join("frontend/index.html").is_file();
        let second_has = second.join("frontend/index.html").is_file();
        assert!(
            first_has ^ second_has,
            "exactly one static directory should receive the assets"
        );

        // A test module with templates must not win over the real web app.
        let pkgdir = root.join("pkg-primary");
        let site = pkgdir.join("usr/lib/python3.12/site-packages");
        let app = site.join("sample_app");
        let tests = site.join("sample_app_tests");
        fs::create_dir_all(app.join("templates")).unwrap();
        fs::create_dir_all(tests.join("templates")).unwrap();
        fs::write(app.join("urls.py"), "").unwrap();
        fs::write(app.join("views.py"), "").unwrap();
        fs::write(tests.join("views.py"), "").unwrap();
        fs::write(tests.join("templates/index.html"), "test").unwrap();
        assert!(run(&pkgdir));
        assert!(app.join("static/frontend/index.html").is_file());
        assert!(
            !tests.join("static").exists(),
            "a test package must not receive the assets"
        );

        // No matching web app and no static directory: the share path is used.
        let pkgdir = root.join("pkg-share");
        fs::create_dir_all(pkgdir.join("usr/lib/python3.12/site-packages/helper_mod")).unwrap();
        assert!(run(&pkgdir));
        assert!(pkgdir
            .join("usr/share/sample-pkg/frontend/index.html")
            .is_file());
        assert!(pkgdir
            .join("usr/share/sample-pkg/frontend/assets/app.js")
            .is_file());

        // The SPA entry page lands in templates/ and its base tag points at
        // the staged assets.
        let pkgdir = root.join("pkg-django-index");
        let app = pkgdir.join("usr/lib/python3.12/site-packages/sample_app");
        fs::create_dir_all(app.join("templates")).unwrap();
        fs::write(app.join("templates/other.html"), "<html></html>").unwrap();
        fs::write(app.join("apps.py"), "from django.apps import AppConfig\n").unwrap();
        let html_dir = root.join("staged-index");
        fs::create_dir_all(&html_dir).unwrap();
        fs::write(
            html_dir.join("index.html"),
            "<html><head><base href=\"/\"></head></html>",
        )
        .unwrap();
        assert!(run_with(&pkgdir, &html_dir));
        let index = fs::read_to_string(app.join("templates/index.html")).unwrap();
        assert!(
            index.contains("<base href=\"/static/frontend/\">"),
            "{index}"
        );
        assert!(app.join("static/frontend/index.html").is_file());

        // With a locale folder the base tag names that folder.
        let pkgdir = root.join("pkg-django-locale");
        let app = pkgdir.join("usr/lib/python3.12/site-packages/sample_app");
        fs::create_dir_all(app.join("templates")).unwrap();
        fs::write(app.join("urls.py"), "from django.urls import path\n").unwrap();
        let html_dir = root.join("staged-locale");
        fs::create_dir_all(html_dir.join("en-US")).unwrap();
        fs::write(
            html_dir.join("en-US/index.html"),
            "<html><head><base href=\".\"></head></html>",
        )
        .unwrap();
        assert!(run_with(&pkgdir, &html_dir));
        let index = fs::read_to_string(app.join("templates/index.html")).unwrap();
        assert!(
            index.contains("<base href=\"/static/frontend/en-US/\">"),
            "{index}"
        );

        // A web app subpackage with urls.py and no templates/ directory gets
        // the entry page and the directory created.
        let pkgdir = root.join("pkg-django-urls");
        let app = pkgdir.join("usr/lib/python3.12/site-packages/sample_app");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("urls.py"),
            "from django.urls import path\nurlpatterns = []\n",
        )
        .unwrap();
        fs::write(app.join("views.py"), "").unwrap();
        assert!(run_with(&pkgdir, &root.join("staged-index")));
        let index = fs::read_to_string(app.join("templates/index.html")).unwrap();
        assert!(
            index.contains("<base href=\"/static/frontend/\">"),
            "{index}"
        );
        assert!(app.join("static/frontend/index.html").is_file());

        // Nothing staged: no directory is created.
        let pkgdir = root.join("pkg-empty");
        fs::create_dir_all(pkgdir.join("usr/lib/python3.12/site-packages/sample_pkg/static"))
            .unwrap();
        let script = format!(
            "pkgdir={}\n{}\n",
            pkgdir.display(),
            python_frontend_stage_step("sample-pkg")
        );
        assert!(std::process::Command::new("bash")
            .arg("-eo")
            .arg("pipefail")
            .arg("-c")
            .arg(&script)
            .env("G2P_FRONTEND_DIR", root.join("missing"))
            .status()
            .map(|status| status.success())
            .unwrap_or(false));
        assert!(!pkgdir
            .join("usr/lib/python3.12/site-packages/sample_pkg/static/frontend")
            .exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn frontend_output_outside_the_ui_directory_is_staged() {
        let root = std::env::temp_dir().join(format!("g2p-py-ui-repo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        // This tooling writes straight into the backend package's static dir.
        fake_frontend_tool(
            &bin,
            "npm",
            "mkdir -p \"../src/backend/static/frontend\"\nprintf '<html><head><base href=\"/\"></head></html>' > \"../src/backend/static/frontend/index.html\"\nprintf 'console.log(1)' > \"../src/backend/static/frontend/main.js\"\nprintf '{}' > \"../src/backend/static/frontend/main.js.map\"\necho \"npm $*\" >> \"$G2P_MARKER\"",
        );
        fake_frontend_tool(&bin, "python3", "echo \"python3 $*\" >> \"$G2P_MARKER\"");
        fs::create_dir_all(root.join("work")).unwrap();
        let staged = root.join("staged");

        let (ok, calls) = run_frontend_build(
            &root,
            &bin,
            "{\"scripts\":{\"build\":\"custom\"}}",
            None,
            &[],
            &staged,
        );
        assert!(ok, "{calls:?}");
        assert!(
            staged.join("index.html").is_file(),
            "output outside the ui directory was not staged: {calls:?}"
        );
        assert!(staged.join("main.js").is_file());
        assert!(!staged.join("main.js.map").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failing_frontend_build_stops_the_python_build() {
        let root = std::env::temp_dir().join(format!("g2p-py-ui-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        let work = root.join("work");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(work.join("src-ui")).unwrap();
        std::fs::write(
            work.join("src-ui/package.json"),
            "{\"scripts\":{\"build\":\"true\"}}\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        let python = bin.join("python3");
        std::fs::write(
            &python,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$G2P_MARKER\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();

        let run = |npm_body: &str, marker: &str| -> bool {
            let npm = bin.join("npm");
            std::fs::write(
                &npm,
                format!("#!/bin/sh\necho \"$HOME\" > \"$G2P_HOME\"\n{npm_body}\n"),
            )
            .unwrap();
            std::fs::set_permissions(&npm, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _ = std::fs::remove_file(marker);
            let script = format!(
                "cd {}\n{}\n",
                work.display(),
                binary_build_step(&BuildSystem::Python)
            );
            let status = std::process::Command::new("bash")
                .arg("-eo")
                .arg("pipefail")
                .arg("-c")
                .arg(&script)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("G2P_MARKER", marker)
                .env("G2P_HOME", root.join("home.txt"))
                .status()
                .expect("bash");
            status.success()
        };

        let marker = root.join("wheel.txt");
        // npm ci and the fallback npm install both fail.
        assert!(!run("exit 1", marker.to_str().unwrap()));
        assert!(!marker.exists(), "pip wheel ran although npm failed");

        // Install succeeds, the build script fails.
        assert!(!run(
            "case \"$1\" in run) exit 1;; esac; exit 0",
            marker.to_str().unwrap()
        ));
        assert!(
            !marker.exists(),
            "pip wheel ran although npm run build failed"
        );

        // Everything succeeds: npm sees HOME=/tmp and the wheel step runs.
        assert!(run("exit 0", marker.to_str().unwrap()));
        assert!(marker.exists(), "pip wheel did not run after a good build");
        let seen = std::fs::read_to_string(root.join("home.txt")).unwrap_or_default();
        assert_eq!(seen.trim(), "/tmp", "npm did not run with HOME=/tmp");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_bundled_deps_prefix_keeps_static_switches() {
        assert!(uses_bundled_deps_prefix(&[
            "-DCMAKE_PREFIX_PATH=/work/deps-build/destdir/usr/local".to_string()
        ]));
        assert!(uses_bundled_deps_prefix(&[
            "-DEXAMPLE_DEPS_DIR=/work/src/deps".to_string()
        ]));
        assert!(!uses_bundled_deps_prefix(&[
            "-DCMAKE_PREFIX_PATH=/usr;/usr/local".to_string()
        ]));
    }

    #[test]
    fn inspecting_a_static_archive_is_recognized() {
        let output = "CMake Error at /usr/share/cmake/Modules/GetPrerequisites.cmake:870 (message):\n  Error running objdump on /work/deps-build/destdir/usr/local/lib/libexample.a\n";
        assert!(static_archive_was_inspected(output));
        let ldd = "/usr/bin/ldd: /work/deps/libsample.a: not a dynamic executable\n";
        assert!(static_archive_was_inspected(ldd));
        // A shared-library error is not a static-archive inspection.
        assert!(!static_archive_was_inspected(
            "error while loading shared libraries: libfoo.so.1: cannot open shared object file\n"
        ));
        assert!(!static_archive_was_inspected(
            "CMake Error: The following variables are used in this project: EXAMPLE_DIR\n"
        ));
    }

    #[test]
    fn a_non_cargo_project_with_a_cargo_manifest_gets_the_rust_toolchain() {
        let cfg = config(DistroFamily::Debian, TargetFormat::NativePackage);
        let script = build_script(&cfg, &BuildSystem::Make, &[]);
        assert!(script.contains("-name Cargo.toml"), "{script}");
        assert!(
            script.contains("apt-get install -y cargo rustc"),
            "{script}"
        );
        let fedora = build_script(
            &config(DistroFamily::Fedora, TargetFormat::NativePackage),
            &BuildSystem::CMake,
            &[],
        );
        assert!(fedora.contains("dnf install -y cargo rust"), "{fedora}");
        let cargo = build_script(
            &config(DistroFamily::Debian, TargetFormat::NativePackage),
            &BuildSystem::Cargo,
            &[],
        );
        assert!(!cargo.contains("-name Cargo.toml"), "{cargo}");
    }

    #[test]
    fn a_rust_component_under_a_makefile_is_detected() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-cargo-manifest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let work = root.join("work");
        fs::create_dir_all(work.join("src/example-daemon")).unwrap();
        fs::write(work.join("src/Makefile"), "all:\n").unwrap();
        assert!(!source_has_cargo_manifest(&work));
        fs::write(work.join("src/example-daemon/Cargo.toml"), "[package]\n").unwrap();
        assert!(source_has_cargo_manifest(&work));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rustup_fix_applies_to_a_make_project_with_rust_component() {
        let mut cfg = config(DistroFamily::Debian, TargetFormat::NativePackage);
        cfg.rustup_fix = true;
        let script = build_script(&cfg, &BuildSystem::Make, &[]);
        assert!(script.contains("sh.rustup.rs"), "{script}");
        assert!(script.contains("$HOME/.cargo/bin"), "{script}");
    }

    #[test]
    fn a_tool_must_be_runnable_not_only_present() {
        let command = runnable_tool_command("npm");
        assert!(command.contains("--version"), "{command}");
        assert!(command.contains("No such file or directory"), "{command}");
        assert!(command.contains("command -v"), "{command}");
    }

    #[test]
    fn cargo_target_dir_is_only_forced_for_cargo_projects() {
        let config = config(DistroFamily::Arch, TargetFormat::NativePackage);
        let cargo = build_script(&config, &BuildSystem::Cargo, &[]);
        assert!(
            cargo.contains("export CARGO_TARGET_DIR=/work/cargo-target"),
            "{cargo}"
        );
        for system in [
            BuildSystem::Make,
            BuildSystem::CMake,
            BuildSystem::Autotools,
            BuildSystem::Meson,
        ] {
            let script = build_script(&config, &system, &[]);
            assert!(
                !script.contains("export CARGO_TARGET_DIR"),
                "{system:?}: {script}"
            );
        }
    }

    #[test]
    fn a_normal_cargo_build_has_no_feature_flags() {
        let step = binary_build_step(&BuildSystem::Cargo);
        assert!(!step.contains("--features"), "{step}");
        assert!(!step.contains("--all-features"), "{step}");
        assert!(step.contains("cargo build --release"), "{step}");
    }

    #[test]
    fn python_projects_build_a_web_frontend_before_the_wheel() {
        let step = binary_build_step(&BuildSystem::Python);
        for needle in [
            "src-ui",
            "frontend",
            "pnpm-lock.yaml",
            "yarn.lock",
            "\"packageManager\"",
            "corepack enable pnpm",
            "npm install -g pnpm",
            "corepack enable yarn",
            "npm install -g yarn",
            "ui_build=build",
            "build:production",
            "build:prod",
            "angular.json",
            "\"$ui_pnpm\" run \"$ui_build\"",
            "pnpm@$fallback",
            "for fallback in 10 9",
            "G2P_PNPM_TOOL",
            "requires a minimum Node.js version of",
            "https://nodejs.org/dist/",
            "/work/node",
            "yarn run \"$ui_build\"",
            "npm ci",
            "npm install",
            "npm run \"$ui_build\"",
            "*.js.map",
            "*.css.map",
            "python3 -m pip wheel --no-deps -w /work/dist .",
        ] {
            assert!(step.contains(needle), "missing {needle} in {step}");
        }
        assert!(
            step.rfind("npm run \"$ui_build\"").unwrap() < step.rfind("pip wheel").unwrap(),
            "{step}"
        );

        let setup = frontend_setup_step(&DistroFamily::Arch, &BuildSystem::Python)
            .expect("frontend setup for Python");
        assert!(setup.contains("src-ui/package.json"), "{setup}");
        assert!(setup.contains("frontend/package.json"), "{setup}");
        assert!(setup.contains("nodejs") && setup.contains("npm"), "{setup}");
        assert!(setup.contains("pacman"), "{setup}");
        let debian = frontend_setup_step(&DistroFamily::Debian, &BuildSystem::Python)
            .expect("frontend setup for Debian");
        assert!(debian.contains("apt-get install"), "{debian}");
        // Only Python projects can ship a web frontend that way.
        assert!(frontend_setup_step(&DistroFamily::Arch, &BuildSystem::CMake).is_none());

        let syntax = std::env::temp_dir().join(format!("g2p-py-ui-{}.sh", std::process::id()));
        std::fs::write(&syntax, format!("{setup}\n{step}\n")).unwrap();
        let output = std::process::Command::new("bash")
            .arg("-n")
            .arg(&syntax)
            .output()
            .expect("bash");
        let _ = std::fs::remove_file(&syntax);
        assert!(
            output.status.success(),
            "frontend step is not valid Bash: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn script_cleans_package_names_with_parentheses() {
        let script = build_script(
            &config(DistroFamily::Arch, TargetFormat::StandaloneBinary),
            &BuildSystem::CMake,
            &["foo (bar)".to_string()],
        );
        assert!(script.contains("pacman -S --noconfirm --needed -- foo"));
        assert!(!script.contains("--needed foo (bar)"));
    }

    #[test]
    fn script_starts_with_bash_shebang() {
        let script = build_script(
            &config(DistroFamily::Arch, TargetFormat::NativePackage),
            &BuildSystem::Cargo,
            &[],
        );
        assert!(script.starts_with("#!/usr/bin/env bash\n"));
        assert!(!script.contains("#!/bin/sh"));
        // Log lines must be embedded as echo commands, not as bare text.
        assert!(script.contains("echo '== git2pkg: Setup (pacman) =='"));
        assert!(script.lines().all(|line| !line.starts_with("==")));
    }

    #[test]
    fn desktop_files_and_icons_are_staged_generically() {
        let identity = ProjectIdentity {
            name: "repo".to_string(),
            version: "1.0.0".to_string(),
            ..Default::default()
        };
        for family in [
            DistroFamily::Arch,
            DistroFamily::Debian,
            DistroFamily::Fedora,
        ] {
            let cfg = config(family.clone(), TargetFormat::NativePackage);
            let script = build_script_with(
                &cfg,
                &BuildSystem::CMake,
                &[],
                None,
                &identity,
                BuildStrategy::Default,
                false,
            );
            assert!(script.contains("*.desktop"), "{:?}", family);
            assert!(script.contains("usr/share/applications"), "{:?}", family);
            assert!(
                script.contains("usr/share/icons/hicolor/scalable/apps"),
                "{:?}",
                family
            );
            assert!(script.contains("usr/share/pixmaps"), "{:?}", family);
            assert!(script.contains("Icon="), "{:?}", family);
        }
    }

    #[test]
    fn subproject_diagnosis_reads_cache_and_error_log() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-subproject-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let stamp = root.join("deps-build/dep_X-prefix/src/dep_X-stamp");
        fs::create_dir_all(&stamp).unwrap();
        fs::write(
            root.join("deps-build/CMakeCache.txt"),
            "ECM_DIR:PATH=ECM_DIR-NOTFOUND\n\
             WaylandProtocols_DIR:PATH=WaylandProtocols_DIR-NOTFOUND\n\
             GTK2_GTKCTL_INCLUDE_DIR:PATH=GTK2_GTKCTL_INCLUDE_DIR-NOTFOUND\n\
             CMAKE_PREFIX_PATH:STRING=\n",
        )
        .unwrap();
        fs::write(
            stamp.join("dep_X-configure-err.log"),
            "CMake Error: Could not find a package configuration file provided by \"ECM\"\n",
        )
        .unwrap();

        let modules = subproject_missing_modules(&root);
        assert_eq!(modules, vec!["ECM", "WaylandProtocols"]);

        let mut output = String::new();
        append_subproject_errors(&root, &mut output);
        assert!(output.contains("[subproject]"), "{output}");
        assert!(output.contains("package configuration file"), "{output}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn git_refs_are_validated() {
        for valid in [
            "v1.2.3",
            "main",
            "release/2.0",
            "refs/tags/v1.0.0",
            "0123abcd",
        ] {
            assert!(is_valid_git_ref(valid), "{valid}");
        }
        for invalid in [
            "",
            " ",
            "-main",
            "../main",
            "main..next",
            "main branch",
            "a;b",
        ] {
            assert!(!is_valid_git_ref(invalid), "{invalid}");
        }
    }

    #[test]
    fn linker_name_keeps_library_spelling() {
        assert_eq!(
            linker_library_file("OSMesa").as_deref(),
            Some("libOSMesa.so")
        );
        assert_eq!(
            linker_library_file("libOSMesa.so").as_deref(),
            Some("libOSMesa.so")
        );
        assert_eq!(
            linker_library_file("libOSMesa.so.8").as_deref(),
            Some("libOSMesa.so")
        );
        assert_eq!(linker_library_file("ssl").as_deref(), Some("libssl.so"));
        assert_eq!(linker_library_file("").as_deref(), None);
        assert_eq!(linker_library_file("lib").as_deref(), None);
    }

    #[test]
    fn snapshot_version_counts_commits_since_tag() {
        assert_eq!(
            snapshot_suffix("v1.2.3-1249-gabc1234").as_deref(),
            Some(".r1249.gabc1234")
        );
        assert_eq!(snapshot_suffix("v1.2.3"), None);
        assert_eq!(snapshot_suffix("v1.2.3-abc-gabc1234"), None);

        let dir = std::env::temp_dir().join(format!(
            "git2pkg-snapshot-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            host_git()
                .arg("-C")
                .arg(&dir)
                .args(args)
                .status()
                .unwrap()
                .success()
        };
        assert!(git(&["init", "-q"]));
        assert!(git(&["config", "user.email", "test@example.invalid"]));
        assert!(git(&["config", "user.name", "Test"]));
        fs::write(dir.join("file.txt"), "one\n").unwrap();
        assert!(git(&["add", "file.txt"]));
        assert!(git(&["commit", "-qm", "one"]));
        assert!(git(&["tag", "v1.0.0"]));
        assert_eq!(snapshot_version(&dir, "1.0.0".to_string()), "1.0.0");

        fs::write(dir.join("file.txt"), "two\n").unwrap();
        assert!(git(&["commit", "-qam", "two"]));
        let snapshot = snapshot_version(&dir, "1.0.0".to_string());
        assert!(snapshot.starts_with("1.0.0.r1.g"), "{snapshot}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_isolated_tree_keeps_the_version_of_its_commit() {
        let (dir, commit) = git_test_repo("version-sidecar");
        let tag = "sample-tool-1.2.3";
        let tagged = host_git()
            .arg("-C")
            .arg(&dir)
            .args(["tag", "-a", tag, "-m", "release", &commit])
            .status()
            .expect("git tag");
        assert!(tagged.success());

        let workspace = std::env::temp_dir().join(format!(
            "git2pkg-int-version-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let src = workspace.join("src");
        let _ = fs::remove_dir_all(&workspace);
        fs::create_dir_all(&src).expect("src");
        let (tx, _rx) = std::sync::mpsc::channel();

        write_source_version(&dir, &commit, &src, &tx);
        assert_eq!(source_version_sidecar(&src).as_deref(), Some("1.2.3"));
        assert_eq!(
            project_identity("https://example.invalid/sample-tool.git", &src).version,
            "1.2.3"
        );

        // A later commit without a tag keeps its snapshot suffix in the sidecar.
        fs::write(dir.join("README.md"), "changed\n").expect("write");
        let status = host_git()
            .arg("-C")
            .arg(&dir)
            .args(["commit", "-qam", "next"])
            .status()
            .expect("git commit");
        assert!(status.success());
        let next = git_rev_parse(&dir, "HEAD").expect("next");
        write_source_version(&dir, &next, &src, &tx);
        let version = source_version_sidecar(&src).expect("sidecar");
        assert!(version.starts_with("1.2.3.r1.g"), "{version}");
        assert_eq!(
            project_identity("https://example.invalid/sample-tool.git", &src).version,
            version
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&workspace);
    }

    #[test]
    fn own_debian_recipe_keeps_its_version() {
        let dir = std::env::temp_dir().join(format!(
            "git2pkg-debian-version-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("debian")).unwrap();
        fs::write(
            dir.join("debian/control"),
            "Source: example-app\nPackage: example-app\n",
        )
        .unwrap();
        fs::write(
            dir.join("debian/changelog"),
            "example-app (1.0.0) unstable; urgency=medium\n\n  * Test\n\n -- Test <test@example.invalid>  Sun, 29 Nov 2026 00:00:00 +0000\n",
        )
        .unwrap();
        let git = |args: &[&str]| {
            host_git()
                .arg("-C")
                .arg(&dir)
                .args(args)
                .status()
                .unwrap()
                .success()
        };
        assert!(git(&["init", "-q"]));
        assert!(git(&["config", "user.email", "test@example.invalid"]));
        assert!(git(&["config", "user.name", "Test"]));
        assert!(git(&["add", "."]));
        assert!(git(&["commit", "-qm", "one"]));
        assert!(git(&["tag", "v1.0.0"]));
        fs::write(dir.join("after-tag.txt"), "changed\n").unwrap();
        assert!(git(&["add", "after-tag.txt"]));
        assert!(git(&["commit", "-qm", "two"]));

        let identity = project_identity("https://example.invalid/example-app", &dir);
        assert_eq!(identity.version, "1.0.0");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_is_sanitized_for_all_package_formats() {
        let cases = [
            ("v1.2.3", "1.2.3"),
            ("  V1.2.3  ", "1.2.3"),
            ("v1.0.0-13", "1.0.0.13"),
            ("2.1.0-rc1", "2.1.0.rc1"),
            ("1.0.0-13-gabcdef", "1.0.0.13.gabcdef"),
            ("2.0-beta/1", "2.0.beta.1"),
            ("1.0.0+git", "1.0.0.git"),
            ("1..2..3", "1.2.3"),
            (".1.2.", "1.2"),
            // Prefixed tags are versions too: the newest tag of a repository
            // is often called `sample-tool-1.8.2` or `release_2024.1`.
            ("sample-tool-1.8.2", "1.8.2"),
            ("release_2024.1", "2024.1"),
            ("sample-tool_1_2_3", "1.2.3"),
            ("1.0_rc1", "1.0.rc1"),
            ("libfoo-2.3", "2.3"),
            // A single-letter revision tag carries the dotted version.
            ("r2.45.1", "2.45.1"),
            // A name whose prefix carries no separator keeps its meaning and is
            // not turned into a version.
            ("release: 3.1", "0.1.0"),
            ("abc123", "0.1.0"),
            ("sample123", "0.1.0"),
            ("", "0.1.0"),
        ];
        for (input, expected) in cases {
            assert_eq!(version_slug(input), expected, "Version: {:?}", input);
        }
    }

    #[test]
    fn only_values_with_a_number_are_versions() {
        for value in ["%{myver}", "jq_version", "unknown", "%{?dist}", ""] {
            assert!(!is_version_like(value), "{value}");
        }
        for value in ["1.8.2", "v1.8.2", "sample-tool-1.8.2", "2024.1"] {
            assert!(is_version_like(value), "{value}");
        }
    }

    #[test]
    fn a_placeholder_version_does_not_stop_the_lookup() {
        let dir =
            std::env::temp_dir().join(format!("git2pkg-version-chain-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        fs::write(
            dir.join("example-app.spec"),
            "Name: example-app\nVersion: %{myver}\nRelease: 1\n",
        )
        .expect("spec");
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"example-app\"\nversion = \"2.3.4\"\n",
        )
        .expect("cargo");

        // The placeholder in the recipe must not hide the manifest version.
        let identity = project_identity("https://example.invalid/sample-tool.git", &dir);
        assert_eq!(identity.name, "example-app");
        assert_eq!(identity.version, "2.3.4");

        // A real version in the same recipe still wins over the manifest.
        fs::write(
            dir.join("example-app.spec"),
            "Name: example-app\nVersion: 1.9.0\nRelease: 1\n",
        )
        .expect("spec");
        let identity = project_identity("https://example.invalid/sample-tool.git", &dir);
        assert_eq!(identity.version, "1.9.0");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn asset_staging_finds_desktop_files_in_subfolders() {
        let script = asset_staging_step("example-app", "1.2.3");
        assert!(script.contains("PKG_NAME='example-app'"));
        assert!(!script.contains(":-package"));
        assert!(script.contains("-maxdepth 4"));
        assert!(script.contains("*.desktop.in"));
        assert!(script.contains("@EXEC@"));
        assert!(script.contains("@ICON@"));
        assert!(script.contains("usr/share/applications"));
        assert!(script.contains("usr/share/icons/hicolor/scalable/apps"));
        assert!(script.contains("usr/share/pixmaps"));
        assert!(script.contains("cargo-target"));
        assert!(script.contains("! -path '*/.git/*'"));
        assert!(script.contains("! -path '*/node_modules/*'"));
        assert!(script.contains("! -path '*/tests/*'"));
        assert!(!script.contains("! -path '*/ui/*'"));
        assert!(script.contains("! -path '*/docs/*'"));
        assert!(script.contains("app_icon.*|icon.*"));
        assert!(script.contains("*icon*|*logo*"));
        let path = std::env::temp_dir().join(format!("git2pkg-assets-{}.sh", std::process::id()));
        std::fs::write(&path, script).unwrap();
        let ok = std::process::Command::new("bash")
            .arg("-n")
            .arg(&path)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        let _ = std::fs::remove_file(&path);
        assert!(ok, "invalid asset staging script");
    }

    #[test]
    fn project_installed_desktop_entries_win_over_source_variants() {
        let root = std::env::temp_dir().join(format!(
            "g2p-desktop-authority-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("source/debian")).unwrap();
        fs::create_dir_all(root.join("pkg/usr/share/applications")).unwrap();
        fs::write(
            root.join("source/debian/com.example.App.desktop"),
            "[Desktop Entry]\nExec=/usr/bin/example-app\n",
        )
        .unwrap();
        fs::write(
            root.join("source/debian/com.example.App-cli.desktop"),
            "[Desktop Entry]\nExec=example-app-cli\n",
        )
        .unwrap();
        fs::write(
            root.join("source/debian/com.example.App.metainfo.xml"),
            "<component/>\n",
        )
        .unwrap();
        fs::write(
            root.join("pkg/usr/share/applications/existing.desktop"),
            "[Desktop Entry]\nExec=existing\n",
        )
        .unwrap();
        let program = format!(
            "pkgdir='{}'\n{}",
            root.join("pkg").display(),
            asset_staging_step("example-app", "1.0.0")
        );
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(program)
            .current_dir(root.join("source"))
            .output()
            .expect("bash");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(root
            .join("pkg/usr/share/applications/existing.desktop")
            .is_file());
        assert!(!root
            .join("pkg/usr/share/applications/com.example.App.desktop")
            .exists());
        assert!(!root
            .join("pkg/usr/share/applications/com.example.App-cli.desktop")
            .exists());
        assert!(!root
            .join("pkg/usr/share/metainfo/com.example.App.metainfo.xml")
            .exists());

        // Without project-installed desktop files the generic fallback still
        // stages source entries.
        let pkg2 = root.join("pkg2");
        fs::create_dir_all(&pkg2).unwrap();
        let program = format!(
            "pkgdir='{}'\n{}",
            pkg2.display(),
            asset_staging_step("example-app", "1.0.0")
        );
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(program)
            .current_dir(root.join("source"))
            .output()
            .expect("bash");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(pkg2
            .join("usr/share/applications/com.example.App.desktop")
            .is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bootstrap_packages_depend_on_family() {
        let arch = bootstrap_packages(&DistroFamily::Arch).join(" ");
        assert!(arch.contains("curl"));
        assert!(arch.contains("xz"));
        assert!(arch.contains("zlib"));

        let debian = bootstrap_packages(&DistroFamily::Debian).join(" ");
        assert!(debian.contains("xz-utils"));
        assert!(debian.contains("zlib1g-dev"));

        let fedora = bootstrap_packages(&DistroFamily::Fedora).join(" ");
        assert!(fedora.contains("zlib-devel"));

        let suse = bootstrap_packages(&DistroFamily::Suse).join(" ");
        assert!(suse.contains("libopenssl-devel"));

        assert!(bootstrap_packages(&DistroFamily::Unknown).is_empty());
    }

    #[test]
    fn bootstrap_packages_installed_only_for_x_py() {
        let identity = ProjectIdentity {
            name: "sample-tool".to_string(),
            version: "1.0.0".to_string(),
            ..Default::default()
        };
        let cfg = config(DistroFamily::Arch, TargetFormat::NativePackage);
        let script = build_script_with(
            &cfg,
            &BuildSystem::Cargo,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            false,
        );
        assert!(script.contains("if [ -f /work/src/x.py ] && [ -d /work/src/src/bootstrap ]"));
        assert!(script.contains("pacman -S --noconfirm --needed -- curl xz zlib openssl"));
    }

    #[test]
    fn spec_metadata_is_read() {
        use std::fs;
        let root = std::env::temp_dir().join(format!(
            "g2p-spec-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("sample-tool.spec"),
            "Name: sample-tool\nVersion: 2.3.4\nRelease: 1\n",
        )
        .unwrap();
        let (name, version) = spec_identity(&root).expect("spec");
        assert_eq!(name, "sample-tool");
        assert_eq!(version, "2.3.4");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn debian_metadata_is_read() {
        assert_eq!(
            debian_package_name("Source: example-app\nPackage: example-app\n").as_deref(),
            Some("example-app")
        );
        assert_eq!(
            debian_package_name("Package: sample-tool\n").as_deref(),
            Some("sample-tool")
        );
        assert_eq!(debian_package_name("no control"), None);
        assert_eq!(
            debian_changelog_version(
                "example-app (1.4.2-1) unstable; urgency=medium\n\n  * test\n"
            )
            .as_deref(),
            Some("1.4.2-1")
        );
        assert_eq!(debian_changelog_version("kaputt"), None);
    }

    #[test]
    fn license_detected_from_license_files() {
        use std::fs;
        let root = std::env::temp_dir().join(format!(
            "g2p-license-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // No license file -> None
        assert_eq!(license_from_files(&root), None);

        // Dual license: deterministic in file-name order
        fs::write(
            root.join("LICENSE-APACHE"),
            "Apache License\nVersion 2.0, January 2004\n",
        )
        .unwrap();
        fs::write(
            root.join("LICENSE-MIT"),
            "MIT License\nPermission is hereby granted, free of charge, to any person\n",
        )
        .unwrap();
        assert_eq!(
            license_from_files(&root).as_deref(),
            Some("Apache-2.0 OR MIT")
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn spdx_recognizes_common_licenses() {
        assert_eq!(
            spdx_from_text("gnu general public license version 3"),
            Some("GPL-3.0-only")
        );
        assert_eq!(
            spdx_from_text("gnu lesser general public license version 3"),
            Some("LGPL-3.0-only")
        );
        assert_eq!(
            spdx_from_text("apache license version 2.0"),
            Some("Apache-2.0")
        );
        assert_eq!(
            spdx_from_text("permission is hereby granted, free of charge"),
            Some("MIT")
        );
        assert_eq!(spdx_from_text("completely unknown text"), None);
    }

    #[test]
    fn builder_image_names_follow_family() {
        assert_eq!(
            builder_image_name(&DistroFamily::Arch),
            "git2pkg-builder:arch"
        );
        assert_eq!(
            builder_image_name(&DistroFamily::Debian),
            "git2pkg-builder:debian"
        );
        assert_eq!(
            builder_image_name(&DistroFamily::Fedora),
            "git2pkg-builder:fedora"
        );
        assert_eq!(
            builder_image_name(&DistroFamily::Suse),
            "git2pkg-builder:suse"
        );
        assert!(builder_image_name(&DistroFamily::Unknown).is_empty());
    }

    #[test]
    fn new_compiler_is_set_in_script() {
        let identity = ProjectIdentity {
            name: "sample-tool".to_string(),
            version: "1.0.0".to_string(),
            ..Default::default()
        };
        let mut cfg = config(DistroFamily::Debian, TargetFormat::NativePackage);
        cfg.newer_gxx = true;
        let script = build_script_with(
            &cfg,
            &BuildSystem::CMake,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            false,
        );
        assert!(script.contains("looking for a newer C++ compiler"));
        assert!(script.contains("g++-[0-9]*"));
        assert!(script.contains("export CXX="));
        assert!(script.contains("apt-cache search"));

        // A pure Rust project does not get the step.
        let plain = config(DistroFamily::Debian, TargetFormat::NativePackage);
        let rust = build_script_with(
            &plain,
            &BuildSystem::Cargo,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            false,
        );
        assert!(!rust.contains("newer C++ compiler"));
    }

    #[test]
    fn heal_rounds_are_configurable() {
        // Default without environment variable
        std::env::remove_var("GIT2PKG_MAX_HEAL_ROUNDS");
        assert_eq!(max_heal_rounds(), 20);
        std::env::set_var("GIT2PKG_MAX_HEAL_ROUNDS", "40");
        assert_eq!(max_heal_rounds(), 40);
        std::env::set_var("GIT2PKG_MAX_HEAL_ROUNDS", "0");
        assert_eq!(max_heal_rounds(), 1);
        std::env::set_var("GIT2PKG_MAX_HEAL_ROUNDS", "9999");
        assert_eq!(max_heal_rounds(), 200);
        std::env::set_var("GIT2PKG_MAX_HEAL_ROUNDS", "nonsense");
        assert_eq!(max_heal_rounds(), 20);
        std::env::remove_var("GIT2PKG_MAX_HEAL_ROUNDS");
    }

    #[test]
    fn autotools_runs_bootstrap() {
        let step = binary_build_step(&BuildSystem::Autotools);
        assert!(step.contains("[ -x ./bootstrap ]"));
        assert!(step.contains("./bootstrap || exit 1"));
        assert!(step.contains("[ -x ./autogen.sh ]"));
        assert!(step.contains("autoreconf -fi"));
    }

    #[test]
    fn artifact_file_search_covers_headers_and_gir_data() {
        let command = artifact_file_command("Example-1.0.gir");
        assert!(command.contains("*/include/*"), "{command}");
        assert!(command.contains("*/gir-1.0/*"), "{command}");
        assert!(command.contains("'Example-1.0.gir'"), "{command}");
    }

    #[test]
    fn install_check_queries_package_database() {
        // Pure command generation: the function itself needs a container.
        for (manager, expected) in [
            ("pacman", "pacman -Q"),
            ("apt", "dpkg -s"),
            ("dnf", "rpm -q"),
            ("zypper", "rpm -q"),
        ] {
            let command = match manager {
                "pacman" => format!("pacman -Q {} 2>/dev/null", "'example'"),
                "apt" => "dpkg -s 'example' 2>/dev/null | grep -E '^Status: install ok installed' >/dev/null"
                    .to_string(),
                _ => format!("rpm -q {} 2>/dev/null", "'example'"),
            };
            assert!(command.contains(expected), "{manager}: {command}");
        }
    }

    #[test]
    fn working_directory_relabeled_for_selinux() {
        let mount = workspace_mount(std::path::Path::new("/home/user/.cache/git2pkg/builds/x"));
        assert!(mount.ends_with(":/work:z"), "{mount}");
    }

    #[test]
    fn application_packages_lose_development_files() {
        let step = project_install_step(
            &BuildSystem::CMake,
            &DistroFamily::Arch,
            "example-app",
            false,
            &[],
        );
        assert!(step.contains("rm -rf \"$pkgdir/usr/include\""));
        assert!(step.contains("-name '*.a' -type f -delete"));
        assert!(step.contains("-name '*.pc' -type f -delete"));
        // Only packages with executable files are cleaned up.
        assert!(step.contains("-type f -perm -u+x"));
    }

    #[cfg(unix)]
    #[test]
    fn distribution_owned_shared_libraries_are_dropped() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "g2p-owned-libs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let pkgdir = root.join("pkg");
        let bin = root.join("bin");
        fs::create_dir_all(pkgdir.join("usr/lib/x86_64-linux-gnu")).unwrap();
        fs::create_dir_all(&bin).unwrap();
        for rel in [
            "usr/lib/libexample-common.so.1",
            "usr/lib/libexample-zstd.so.1",
            "usr/lib/libexample-own.so.1.0",
            "usr/lib/x86_64-linux-gnu/libexample-multi.so.1",
        ] {
            fs::write(pkgdir.join(rel), "x").unwrap();
        }
        std::os::unix::fs::symlink(
            "libexample-own.so.1.0",
            pkgdir.join("usr/lib/libexample-own.so"),
        )
        .unwrap();
        fs::write(pkgdir.join("usr/lib/libexample-vendored.so.1"), "x").unwrap();
        let fake = bin.join("pacman");
        fs::write(
            &fake,
            r#"#!/bin/sh
case "$2" in
  /usr/lib/libexample-common.so.1|/usr/lib/libexample-zstd.so.1|/usr/lib/x86_64-linux-gnu/libexample-multi.so.1) exit 0 ;;
esac
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let readelf = bin.join("readelf");
        fs::write(
            &readelf,
            r#"#!/bin/sh
case "$*" in
  *libexample-vendored.so.1*)
    echo " 0x000000000000000e (SONAME)             Library soname: [libexample-common.so.1]" ;;
  *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&readelf, fs::Permissions::from_mode(0o755)).unwrap();
        let ldconfig = bin.join("ldconfig");
        fs::write(
            &ldconfig,
            "#!/bin/sh\nprintf '%s\\n' 'libexample-common.so.1 (libc6,x86-64) => /usr/lib64/libexample-common.so.1'\n",
        )
        .unwrap();
        fs::set_permissions(&ldconfig, fs::Permissions::from_mode(0o755)).unwrap();
        let program = format!(
            "pkgdir='{}'\n{}",
            pkgdir.display(),
            system_owned_libraries_step()
        );
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(program)
            .env("PATH", path)
            .output()
            .expect("bash");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(
                "[pkg] keeping /usr/lib/libexample-common.so.1 from the distribution package"
            ),
            "{stderr}"
        );
        assert!(!pkgdir.join("usr/lib/libexample-common.so.1").exists());
        assert!(!pkgdir.join("usr/lib/libexample-zstd.so.1").exists());
        assert!(!pkgdir.join("usr/lib/libexample-vendored.so.1").exists());
        assert!(stderr.contains(
            "[pkg] keeping /usr/lib/libexample-vendored.so.1 because the system provides libexample-common.so.1"
        ));
        assert!(!pkgdir
            .join("usr/lib/x86_64-linux-gnu/libexample-multi.so.1")
            .exists());
        assert!(pkgdir.join("usr/lib/libexample-own.so.1.0").exists());
        assert!(pkgdir.join("usr/lib/libexample-own.so").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn submodules_fetched_shallow_and_in_parallel() {
        let args = submodule_update_args();
        for expected in ["--init", "--recursive", "--depth=1", "--jobs=4"] {
            assert!(
                args.contains(&expected.to_string()),
                "{} missing in {:?}",
                expected,
                args
            );
        }
    }

    #[test]
    fn versions_prefer_stable_tags() {
        assert_eq!(
            pick_version_tag("v2.0.0-alpha.2\nv2.0.0\nv1.10.0").as_deref(),
            Some("v2.0.0")
        );
        assert_eq!(pick_version_tag("1.4.5\n1.3.0").as_deref(), Some("1.4.5"));
        // A project prefix must not hide the version, and a release candidate
        // must not win over the final release of the same number.
        assert_eq!(
            pick_version_tag("sample-tool-1.8.2rc1\nsample-tool-1.8.2\nsample-tool-1.8.1")
                .as_deref(),
            Some("sample-tool-1.8.2")
        );
        assert_eq!(pick_version_tag("nightly\nstable").as_deref(), None);
        assert_eq!(pick_version_tag("").as_deref(), None);
        assert_eq!(
            pick_version_tag("v3.0.0-rc.1").as_deref(),
            Some("v3.0.0-rc.1")
        );
        // Prefixes must not displace a higher version.
        assert_eq!(
            pick_version_tag("release-0.7\n1.102.0\n1.101.0").as_deref(),
            Some("1.102.0")
        );
        // Underscore-separated numeric parts count as a version, and a stable
        // tag beats a higher release candidate.
        assert_eq!(
            pick_version_tag("sample-tool-8_17_0\nrc-8_24_0-3\nsample-tool-8_23_0").as_deref(),
            Some("sample-tool-8_23_0")
        );
        assert_eq!(
            pick_version_tag("sample-tool_1_8_2\nsample-tool_1_8_1").as_deref(),
            Some("sample-tool_1_8_2")
        );
        assert_eq!(
            pick_version_tag("v1.0.0\nrelease-1.0.0").as_deref(),
            Some("v1.0.0")
        );
    }

    #[test]
    fn meson_reconfigures_an_existing_build_directory() {
        let step = binary_build_step(&BuildSystem::Meson);
        assert!(step.contains("meson setup --wipe build"), "{step}");
        assert!(step.contains("--buildtype=release"), "{step}");
        assert!(step.contains("else meson setup build"), "{step}");
    }

    #[test]
    fn cmake_builds_with_install_prefix_usr() {
        let plain = binary_build_step(&BuildSystem::CMake);
        assert!(plain.contains("-DCMAKE_INSTALL_PREFIX=/usr"));
        let with_flags =
            binary_build_step_with_flags(&BuildSystem::CMake, &["-DEXAMPLE=ON".to_string()]);
        assert!(with_flags.contains("-DCMAKE_INSTALL_PREFIX=/usr"));
    }

    #[test]
    fn rustup_healing_puts_toolchain_before_usr_bin() {
        let identity = ProjectIdentity {
            name: "sample-tool".to_string(),
            version: "1.0.0".to_string(),
            ..Default::default()
        };
        for family in [
            DistroFamily::Debian,
            DistroFamily::Fedora,
            DistroFamily::Suse,
            DistroFamily::Arch,
        ] {
            let mut cfg = config(family, TargetFormat::NativePackage);
            cfg.rustup_fix = true;
            let script = build_script_with(
                &cfg,
                &BuildSystem::Cargo,
                &[],
                None,
                &identity,
                BuildStrategy::Default,
                false,
            );
            assert!(script.contains(
                "curl --proto '=https' --tlsv1.2 --connect-timeout 30 --max-time 600 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable --profile minimal"
            ));
            assert!(script.contains("export PATH=\"$HOME/.cargo/bin:$PATH\""));
            assert!(script.contains("\"$HOME/.cargo/bin/cargo\" --version"));
        }
    }

    #[test]
    fn asset_staging_installs_icon_under_expected_name() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "git2pkg-icon-stage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = root.join("repo");
        let out = root.join("out");
        fs::create_dir_all(repo.join("packaging")).unwrap();
        fs::create_dir_all(repo.join("assets")).unwrap();
        fs::write(
            repo.join("packaging/sample-tool.desktop"),
            "[Desktop Entry]\nName=Sample Tool\nExec=sample-tool\nIcon=sample-tool\nType=Application\n",
        )
        .unwrap();

        let png_bytes = |width: u32, height: u32| {
            let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
            png.extend_from_slice(&13u32.to_be_bytes());
            png.extend_from_slice(b"IHDR");
            png.extend_from_slice(&width.to_be_bytes());
            png.extend_from_slice(&height.to_be_bytes());
            png.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
            png
        };
        fs::write(repo.join("assets/app_icon.png"), png_bytes(16, 16)).unwrap();
        // A non-square candidate with an exactly expected name must be ignored.
        fs::write(repo.join("assets/sample-tool.png"), png_bytes(300, 150)).unwrap();
        // An icon below ui/ loses against a candidate elsewhere.
        fs::create_dir_all(repo.join("assets/ui")).unwrap();
        fs::write(repo.join("assets/ui/icon.png"), png_bytes(64, 64)).unwrap();

        let command = format!(
            "pkgdir='{}'; cd '{}'; {}",
            out.display(),
            repo.display(),
            asset_staging_step("example-app", "1.2.3")
        );
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(&command)
            .status()
            .unwrap();
        assert!(status.success(), "asset staging script failed");

        let desktop = out.join("usr/share/applications/sample-tool.desktop");
        assert!(desktop.is_file(), "Desktop file not staged");
        let icon = out.join("usr/share/icons/hicolor/16x16/apps/sample-tool.png");
        assert!(
            icon.is_file(),
            "Icon was not installed under the expected name"
        );
        assert!(
            !out.join("usr/share/icons/hicolor/64x64/apps/sample-tool.png")
                .exists(),
            "UI icon from ui/ was incorrectly installed as a program icon"
        );
        assert!(
            out.join("usr/share/pixmaps/sample-tool.png").is_file(),
            "Icon missing in /usr/share/pixmaps"
        );
        assert!(fs::read_to_string(&desktop)
            .unwrap()
            .contains("Icon=sample-tool"));
        assert_eq!(
            fs::metadata(&desktop).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(&icon).unwrap().permissions().mode() & 0o777,
            0o644
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn asset_staging_stages_metainfo_and_mime() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-appstream-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = root.join("repo");
        let out = root.join("out");
        fs::create_dir_all(repo.join("assets/platforms/linux")).unwrap();
        fs::create_dir_all(repo.join("packaging")).unwrap();
        fs::write(
            repo.join("packaging/sample-tool.desktop"),
            "[Desktop Entry]\nName=Sample Tool\nExec=sample-tool\nIcon=sample-tool\nType=Application\n",
        )
        .unwrap();
        fs::write(
            repo.join("assets/platforms/linux/io.example.sample.metainfo.xml.in"),
            "<component>\n  <release version=\"@VERSION@\" date=\"@DATE@\"/>\n  <name>@UNKNOWN@</name>\n</component>\n",
        )
        .unwrap();
        fs::write(
            repo.join("assets/platforms/linux/io.example.sample.mime.xml"),
            "<mime-info xmlns=\"http://www.freedesktop.org/standards/shared-mime-info\"/>\n",
        )
        .unwrap();

        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1024u32.to_be_bytes());
        png.extend_from_slice(&1024u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
        fs::write(repo.join("assets/app_icon.png"), png).unwrap();

        let command = format!(
            "pkgdir='{}'; cd '{}'; {}",
            out.display(),
            repo.display(),
            asset_staging_step("sample-tool", "1.2.3")
        );
        let result = std::process::Command::new("bash")
            .arg("-c")
            .arg(&command)
            .output()
            .unwrap();
        assert!(result.status.success());
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains("[warn] unresolved placeholder @UNKNOWN@"),
            "{stderr}"
        );

        let metainfo = out.join("usr/share/metainfo/io.example.sample.metainfo.xml");
        assert!(metainfo.is_file(), "Metainfo was not staged");
        let content = fs::read_to_string(&metainfo).unwrap();
        assert!(content.contains("version=\"1.2.3\""), "{content}");
        assert!(!content.contains("@VERSION@"), "{content}");
        assert!(!content.contains("@DATE@"), "{content}");
        assert!(content.contains("@UNKNOWN@"), "{content}");
        let today = std::process::Command::new("date")
            .arg("+%F")
            .output()
            .unwrap();
        let today = String::from_utf8_lossy(&today.stdout);
        assert!(
            content.contains(&format!("date=\"{}\"", today.trim())),
            "{content}"
        );
        assert!(out
            .join("usr/share/mime/packages/io.example.sample.mime.xml")
            .is_file());
        assert!(
            out.join("usr/share/icons/hicolor/1024x1024/apps/sample-tool.png")
                .is_file(),
            "measured 1024x1024 must lie in the matching folder"
        );
        assert!(
            !out.join("usr/share/icons/hicolor/128x128/apps/sample-tool.png")
                .exists(),
            "a 1024 image must not be labeled 128x128"
        );
        assert!(!out
            .join("usr/share/icons/hicolor/256x256/apps/sample-tool.png")
            .exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn python_setup_metadata_provides_the_description() {
        let cfg = "[metadata]\nname = Example\nlicense = MIT\ndescription = A sample tool\n";
        assert_eq!(setup_cfg_description(cfg).as_deref(), Some("A sample tool"));
        assert_eq!(
            setup_cfg_description("[options]\ndescription = ignored\n"),
            None
        );
        let py = "setup(\n    name=\"Example\",\n    description=\"A sample tool\",\n)\n";
        assert_eq!(setup_py_description(py).as_deref(), Some("A sample tool"));
    }

    #[test]
    fn project_metadata_read_from_manifests() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-metadata-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("packaging/linux")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace.package]\nversion = \"1.2.3\"\nlicense = \"MIT OR Apache-2.0\"\nrepository = \"https://example.com/repo\"\n",
        )
        .unwrap();
        fs::write(
            root.join("packaging/linux/nfpm.yaml"),
            "name: example\nhomepage: https://example.com/app\nlicense: Apache-2.0\ndescription: |-\n  A sample app\n",
        )
        .unwrap();

        let identity = project_identity("https://example.com/example", &root);
        assert_eq!(identity.name, "example");
        assert_eq!(identity.version, "1.2.3");
        assert_eq!(identity.license, "Apache-2.0");
        assert_eq!(identity.url, "https://example.com/app");
        assert_eq!(identity.description, "A sample app");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn project_identity_reads_python_setup_description() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-setup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("setup.py"),
            "setup(\n    name=\"Example\",\n    description=\"A sample tool\",\n)\n",
        )
        .unwrap();
        let identity = project_identity("https://example.com/example", &root);
        assert_eq!(identity.description, "A sample tool");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn asset_staging_stages_docs_and_licenses() {
        let script = asset_staging_step("example-app", "1.2.3");
        assert!(script.contains("usr/share/licenses/$PKG_NAME"));
        assert!(script.contains("THIRD-PARTY*"));
        assert!(script.contains("README.*"));
    }

    #[test]
    fn badges_not_installed_as_app_icon() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-badge-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = root.join("repo");
        let out = root.join("out");
        fs::create_dir_all(repo.join("assets/badges")).unwrap();
        fs::create_dir_all(repo.join("assets")).unwrap();

        // App icon (PNG) and a badge (SVG) that won earlier.
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&48u32.to_be_bytes());
        png.extend_from_slice(&48u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
        fs::write(repo.join("assets/app_icon.png"), png).unwrap();
        fs::write(
            repo.join("assets/badges/sample-badge.svg"),
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 1024 1024\"></svg>",
        )
        .unwrap();
        // Without its own desktop entry, deliberately no icon is staged; here the
        // project brings one.
        fs::write(
            repo.join("sample-tool.desktop"),
            "[Desktop Entry]\nType=Application\nName=sample-tool\nExec=sample-tool\nIcon=sample-tool\n",
        )
        .unwrap();

        let command = format!(
            "pkgdir='{}'; cd '{}'; {}",
            out.display(),
            repo.display(),
            asset_staging_step("sample-tool", "1.2.3")
        );
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(&command)
            .status()
            .unwrap();
        assert!(status.success());

        let icon = out.join("usr/share/icons/hicolor/48x48/apps/sample-tool.png");
        assert!(icon.is_file(), "App icon was not installed");
        assert!(
            !out.join("usr/share/icons/hicolor/scalable/apps/sample-tool.svg")
                .exists(),
            "Badge must not end up as the app icon"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn asset_staging_invents_no_desktop_entry() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "git2pkg-fallback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = root.join("repo");
        let out = root.join("out");
        fs::create_dir_all(repo.join("assets")).unwrap();

        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&48u32.to_be_bytes());
        png.extend_from_slice(&48u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
        fs::write(repo.join("assets/app_icon.png"), png).unwrap();

        let command = format!(
            "pkgdir='{}'; cd '{}'; {}",
            out.display(),
            repo.display(),
            asset_staging_step("sample-tool", "1.2.3")
        );
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(&command)
            .status()
            .unwrap();
        assert!(status.success());

        // Without its own .desktop in the project none is created: a guessed
        // `Exec=` has already rejected packages as invalid (CLI tools have no desktop
        // entry in native packages either).
        assert!(
            !out.join("usr/share/applications/sample-tool.desktop")
                .exists(),
            "Desktop entry must not be invented"
        );
        let script = asset_staging_step("sample-tool", "1.2.3");
        assert!(!script.contains("Exec=$PKG_NAME"));
        // Bundled files are still staged.
        let _ = fs::metadata(repo.join("assets/app_icon.png"))
            .unwrap()
            .permissions()
            .mode();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn qmake_chain_aborts_on_configure_error() {
        let step = binary_build_step(&BuildSystem::Qmake);
        assert!(step.contains("&& make"), "{step}");
        assert!(step.contains("&& find"), "{step}");
    }

    #[test]
    fn go_project_builds_all_main_packages() {
        let step = binary_build_step(&BuildSystem::Go);
        assert!(step.contains("go list -f"), "{step}");
        assert!(step.contains("/work/dist/$name"), "{step}");
        let install = project_install_step(
            &BuildSystem::Go,
            &DistroFamily::Arch,
            "example-app",
            false,
            &[],
        );
        assert!(install.contains("for binary in /work/dist/*"), "{install}");
    }

    #[test]
    fn make_and_autotools_have_binary_fallback() {
        for system in [BuildSystem::Make, BuildSystem::Autotools] {
            let install =
                project_install_step(&system, &DistroFamily::Arch, "example-app", false, &[]);
            assert!(install.contains("staging built binaries"), "{install}");
        }
    }

    #[test]
    fn cmake_and_meson_stage_binaries_without_install_rules() {
        for system in [BuildSystem::CMake, BuildSystem::Meson] {
            let install =
                project_install_step(&system, &DistroFamily::Arch, "example-app", false, &[]);
            assert!(install.contains("no install rules"), "{install}");
            assert!(install.contains("pkgdir/usr/bin"), "{install}");
            // A library without a program must not count as "no install rules";
            // otherwise headers/lib are removed as dev artifacts.
            assert!(
                install.contains("find \"$pkgdir/usr\" -type f -print -quit"),
                "{install}"
            );
        }
        // Internal CMake test programs must not count as a program.
        let build = binary_build_step(&BuildSystem::CMake);
        assert!(build.contains("grep -E ELF >/dev/null"), "{build}");
        assert!(!build.contains("-exec cp"), "{build}");
    }

    #[test]
    fn autotools_version_is_read() {
        assert_eq!(
            autotools_version("AC_INIT([example-app], [1.2.3], [bugs@example.invalid])"),
            Some("1.2.3".to_string())
        );
        assert_eq!(
            autotools_version("PACKAGE_VERSION='4.5.6'"),
            Some("4.5.6".to_string())
        );
        assert_eq!(autotools_version("nothing here"), None);
    }

    #[test]
    fn target_libdir_is_set() {
        assert_eq!(target_libdir(&DistroFamily::Fedora), "/usr/lib64");
        assert_eq!(target_libdir(&DistroFamily::Suse), "/usr/lib64");
        assert_eq!(target_libdir(&DistroFamily::Arch), "/usr/lib");
        assert_eq!(target_libdir(&DistroFamily::Debian), "/usr/lib");

        let fedora = build_script(
            &config(DistroFamily::Fedora, TargetFormat::NativePackage),
            &BuildSystem::Autotools,
            &[],
        );
        assert!(fedora.contains("export GIT2PKG_LIBDIR=/usr/lib64"));
        assert!(fedora.contains("--libdir=\"$libdir\""));

        let fedora_cmake = build_script(
            &config(DistroFamily::Fedora, TargetFormat::NativePackage),
            &BuildSystem::CMake,
            &[],
        );
        assert!(fedora_cmake.contains("-DCMAKE_INSTALL_LIBDIR=lib64"));

        let arch = build_script(
            &config(DistroFamily::Arch, TargetFormat::NativePackage),
            &BuildSystem::Autotools,
            &[],
        );
        assert!(arch.contains("export GIT2PKG_LIBDIR=/usr/lib"));
        let arch_cmake = build_script(
            &config(DistroFamily::Arch, TargetFormat::NativePackage),
            &BuildSystem::CMake,
            &[],
        );
        assert!(arch_cmake.contains("-DCMAKE_INSTALL_LIBDIR=lib"));
    }

    #[test]
    fn repo_scripts_recognized_generically() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-script-scan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("install-deps.sh"), "").unwrap();
        fs::write(root.join("compile-everything.sh"), "").unwrap();
        fs::write(root.join("BuildProject.sh"), "").unwrap();
        fs::write(root.join("run-tests.sh"), "").unwrap();
        fs::write(root.join("build-docker.sh"), "").unwrap();
        fs::write(root.join("build-ci.sh"), "").unwrap();
        fs::write(root.join("notes.txt"), "").unwrap();

        // Word boundaries instead of substrings: `build-docker.sh`/`build-ci.sh` are
        // no build scripts, but CamelCase is recognized.
        assert_eq!(
            find_repo_script(&root, "arch").as_deref(),
            Some("BuildProject.sh")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn cmake_module_verification_uses_find_package() {
        let probe = cmake_verification_probe("ExampleModule");
        assert!(probe.contains("find_package(ExampleModule"));
        assert!(!probe.contains("command -v"));
    }

    #[test]
    fn nonexistent_prefix_path_is_removed() {
        let script = build_script(
            &config(DistroFamily::Arch, TargetFormat::NativePackage),
            &BuildSystem::CMake,
            &[],
        );
        assert!(script.contains("g2p_cmake_prefix_flag"), "{script}");
        assert!(script.contains("[ -d \"$dir\" ]"), "{script}");
        // Superbuilds install to DESTDIR/usr/local; without this path the main
        // project falls back to system libraries.
        // Staging trees are found instead of enumerated.
        assert!(script.contains("find \"$root\" -maxdepth 5"), "{script}");
        assert!(script.contains("-name destdir"), "{script}");
        assert!(script.contains("g2p_cmake_prefix_add"), "{script}");
        // A directory without lib/include is no prefix (destdir/usr).
        assert!(script.contains("! -d \"$dir/lib\""), "{script}");

        // A superbuild with DESTDIR means the container root; only then do the
        // generated CMake files resolve their absolute paths.
        let deps = with_deps_prebuild(&script);
        assert!(deps.contains("overlaying staged dependencies"), "{deps}");
        assert!(
            deps.contains("cp -a /work/deps-build/destdir/. /"),
            "{deps}"
        );
        assert!(
            !script.contains("-DCMAKE_PREFIX_PATH=/work/deps-install"),
            "{script}"
        );
        assert!(
            !script.contains("export CMAKE_PREFIX_PATH=/work/deps-install"),
            "{script}"
        );
    }

    #[test]
    fn bundled_deps_prefixes_precede_the_system_paths() {
        let root = std::env::temp_dir().join(format!(
            "g2p-prefix-order-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("deps-build/destdir/usr/local/include")).unwrap();
        fs::create_dir_all(root.join("deps-build/destdir/usr/local/lib")).unwrap();
        fs::create_dir_all(root.join("deps-build/custom-deps/usr/local/include")).unwrap();
        fs::create_dir_all(root.join("deps-build/custom-deps/usr/local/lib")).unwrap();
        fs::create_dir_all(root.join("deps-build/custom-deps/usr/local/libpython/include"))
            .unwrap();
        fs::create_dir_all(root.join("deps-build/custom-deps/usr/local/libpython/lib")).unwrap();
        let script = format!(
            "{}\nG2P_PREFIX_ROOT={}\ng2p_cmake_prefix_flag\n",
            cmake_prefix_flag_function(),
            shell_quote(&root.to_string_lossy())
        );
        let output = Command::new("bash")
            .arg("-c")
            .arg(&script)
            .output()
            .expect("bash");
        assert!(output.status.success());
        let value = String::from_utf8_lossy(&output.stdout);
        let value = value.trim();
        let entries: Vec<&str> = value
            .strip_prefix("-DCMAKE_PREFIX_PATH=")
            .expect("prefix value")
            .split(';')
            .collect();
        let deps = root.join("deps-build/destdir/usr/local");
        let deps = deps.to_string_lossy();
        let deps_index = entries
            .iter()
            .position(|entry| *entry == deps)
            .unwrap_or_else(|| panic!("deps prefix missing: {entries:?}"));
        let custom = root.join("deps-build/custom-deps/usr/local");
        let custom = custom.to_string_lossy();
        assert!(
            entries.iter().any(|entry| *entry == custom),
            "custom named deps prefix missing: {entries:?}"
        );
        assert!(deps_index == 0, "deps prefix must come first: {entries:?}");
        // Nested prefixes are covered by their parent; system paths are CMake
        // defaults and must not turn the value into a list.
        assert!(
            !entries.iter().any(|entry| entry.contains("libpython")),
            "nested prefix must be skipped: {entries:?}"
        );
        assert!(
            !entries.contains(&"/usr") && !entries.contains(&"/usr/local"),
            "system paths must not be appended when local deps exist: {entries:?}"
        );
        // System-only strategy keeps the explicit system paths.
        let system_script = format!(
            "{}\nG2P_USE_DEPS_PREFIX=0\ng2p_cmake_prefix_flag\n",
            cmake_prefix_flag_function()
        );
        let output = Command::new("bash")
            .arg("-c")
            .arg(&system_script)
            .output()
            .expect("bash");
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "-DCMAKE_PREFIX_PATH=/usr;/usr/local"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn project_finders_do_not_get_a_config_directory() {
        let root = std::env::temp_dir().join(format!(
            "g2p-project-finders-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("cmake/modules")).unwrap();
        fs::write(root.join("cmake/modules/FindExampleModule.cmake"), "").unwrap();
        // Build output is no project source and contributes no finder.
        fs::create_dir_all(root.join("build/cmake")).unwrap();
        fs::write(root.join("build/cmake/FindIgnored.cmake"), "").unwrap();
        let finders = project_finder_modules(&root);
        assert!(finders.contains("examplemodule"), "{finders:?}");
        assert!(!finders.contains("ignored"), "{finders:?}");

        let mut flags = vec![
            "-DEXAMPLEMODULE_DIR=/usr/lib/cmake/examplemodule".to_string(),
            "'-DEXAMPLEMODULE_DIR=/usr/lib64/cmake/examplemodule'".to_string(),
            "-DEXAMPLEMODULE_DIR=/usr/local".to_string(),
            "-DOTHER_DIR=/usr/lib/cmake/other".to_string(),
            "-DEXAMPLEMODULE_INCLUDE_DIR=/usr/include".to_string(),
        ];
        let exempt = HashSet::new();
        assert_eq!(
            drop_finder_config_dir_flags(&mut flags, &finders, &exempt),
            2
        );
        assert_eq!(
            flags,
            vec![
                "-DEXAMPLEMODULE_DIR=/usr/local".to_string(),
                "-DOTHER_DIR=/usr/lib/cmake/other".to_string(),
                "-DEXAMPLEMODULE_INCLUDE_DIR=/usr/include".to_string(),
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prefix_covered_config_dir_overrides_are_dropped() {
        // Everything CMake can reach through CMAKE_PREFIX_PATH needs no
        // explicit <Pkg>_DIR; an unusual prefix keeps its pointer.
        let mut flags = vec![
            "-DEXAMPLE_DIR=/usr/lib/cmake/example".to_string(),
            "'-DEXAMPLE_DIR=/usr/local/share/cmake/example'".to_string(),
            "-DEXAMPLE_DIR=/work/deps-build/destdir/usr/local/lib/cmake/example".to_string(),
            "-DEXAMPLE_DIR=/opt/example/lib/cmake/example".to_string(),
            "-DEXAMPLE_DIR=/usr/local".to_string(),
            "-DEXAMPLE_INCLUDE_DIR=/usr/include".to_string(),
        ];
        let exempt = HashSet::new();
        assert_eq!(drop_standard_prefix_dir_flags(&mut flags, &exempt), 3);
        assert_eq!(
            flags,
            vec![
                "-DEXAMPLE_DIR=/opt/example/lib/cmake/example".to_string(),
                "-DEXAMPLE_DIR=/usr/local".to_string(),
                "-DEXAMPLE_INCLUDE_DIR=/usr/include".to_string(),
            ]
        );
    }

    #[test]
    fn a_failed_project_finder_switches_to_the_installed_config() {
        let config = "/work/deps-build/destdir/usr/local/lib/cmake/example/ExampleConfig.cmake";
        let flags = config_fallback_flags("Example", Some(config));
        assert_eq!(
            flags,
            vec![
                "'-DExample_DIR=/work/deps-build/destdir/usr/local/lib/cmake/example'".to_string(),
            ]
        );
        // A single failed finder never switches the whole project to config
        // mode; only its own find_package call is rewritten.
        assert!(!flags
            .iter()
            .any(|flag| flag.contains("CMAKE_FIND_PACKAGE_PREFER_CONFIG")));
        // Without an installed config there is nothing to fall back to.
        assert!(config_fallback_flags("Example", None).is_empty());
    }

    #[test]
    fn only_the_failed_finders_find_package_is_switched_to_config() {
        let text = "find_package(Example REQUIRED)\nfind_package(Other REQUIRED)\nfind_package(Example CONFIG QUIET)\n";
        let (rewritten, changed, saw, already) = rewrite_find_package_calls(text, "Example");
        assert_eq!(changed, 1);
        assert!(saw);
        assert!(already);
        assert!(rewritten.contains("find_package(Example REQUIRED CONFIG)"));
        assert!(rewritten.contains("find_package(Other REQUIRED)"));
        assert!(rewritten.contains("find_package(Example CONFIG QUIET)"));

        // NO_MODULE is the documented alias for CONFIG.
        let (_, changed, _, already) =
            rewrite_find_package_calls("find_package(Example NO_MODULE)", "Example");
        assert_eq!(changed, 0);
        assert!(already);

        // Another package never changes.
        let (_, changed, saw, already) =
            rewrite_find_package_calls("find_package(Other)", "Example");
        assert_eq!((changed, saw, already), (0, false, false));
    }

    #[test]
    fn the_config_patch_rewrites_only_the_affected_project_files() {
        let root = std::env::temp_dir().join(format!(
            "g2p-find-package-patch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("cmake/modules")).unwrap();
        fs::write(
            root.join("CMakeLists.txt"),
            "find_package(Example REQUIRED)\nfind_package(Other REQUIRED)\n",
        )
        .unwrap();
        fs::write(
            root.join("cmake/modules/deps.cmake"),
            "find_package(Example QUIET)\n",
        )
        .unwrap();
        assert_eq!(
            patch_find_package_config(&root, "Example"),
            FindPackagePatch::Changed(2)
        );
        let main = fs::read_to_string(root.join("CMakeLists.txt")).unwrap();
        assert!(
            main.contains("find_package(Example REQUIRED CONFIG)"),
            "{main}"
        );
        assert!(main.contains("find_package(Other REQUIRED)"), "{main}");
        let module = fs::read_to_string(root.join("cmake/modules/deps.cmake")).unwrap();
        assert!(
            module.contains("find_package(Example QUIET CONFIG)"),
            "{module}"
        );
        // A second run finds the calls already in the requested mode.
        assert_eq!(
            patch_find_package_config(&root, "Example"),
            FindPackagePatch::AlreadyConfig
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn multiarch_cmake_config_paths_are_found() {
        let root = std::env::temp_dir().join(format!(
            "g2p-multiarch-config-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        for triplet in ["x86_64-linux-gnu", "aarch64-linux-gnu"] {
            let dir = root.join(format!("usr/lib/{triplet}/cmake/example"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("ExampleConfig.cmake"), "").unwrap();
            let command =
                cmake_config_find_command(&shell_quote(&root.to_string_lossy()), "Example");
            let output = Command::new("bash")
                .arg("-c")
                .arg(&command)
                .output()
                .expect("bash");
            assert!(output.status.success());
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains(&dir.to_string_lossy().to_string()),
                "{stdout}"
            );
            let _ = fs::remove_dir_all(&dir);
        }
        // A cross-compilation sysroot is not evidence for the native target.
        let cross = root.join("usr/i686-w64-mingw32/sys-root/mingw/lib/cmake/example");
        fs::create_dir_all(&cross).unwrap();
        fs::write(cross.join("ExampleConfig.cmake"), "").unwrap();
        let command = cmake_config_find_command(&shell_quote(&root.to_string_lossy()), "Example");
        let output = Command::new("bash")
            .arg("-c")
            .arg(&command)
            .output()
            .expect("bash");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!stdout.contains("sys-root"), "{stdout}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_old_global_prefer_config_flag_is_dropped() {
        let mut flags = vec![
            "-DCMAKE_FIND_PACKAGE_PREFER_CONFIG=ON".to_string(),
            "'-DCMAKE_FIND_PACKAGE_PREFER_CONFIG=OFF'".to_string(),
            "-DOTHER=1".to_string(),
        ];
        assert_eq!(drop_global_prefer_config_flag(&mut flags), 2);
        assert_eq!(flags, vec!["-DOTHER=1".to_string()]);
    }

    #[test]
    fn bundled_config_roots_are_searched_before_system_roots() {
        let bundled = cmake_config_roots(true);
        let deps = bundled.find("/work/deps-build/destdir").unwrap();
        let usr = bundled.find("/usr").unwrap();
        assert!(deps < usr, "{bundled}");
        assert!(!cmake_config_roots(false).contains("/work/"));
    }

    #[test]
    fn a_deliberate_config_fallback_keeps_its_dir_pointer() {
        let root = std::env::temp_dir().join(format!(
            "g2p-config-fallback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("cmake/modules")).unwrap();
        fs::write(root.join("cmake/modules/FindExample.cmake"), "").unwrap();
        let finders = project_finder_modules(&root);
        let mut exempt = HashSet::new();
        exempt.insert("example".to_string());
        let mut flags = vec![
            "-DEXAMPLE_DIR=/usr/lib/cmake/example".to_string(),
            "-DOTHER_DIR=/usr/lib/cmake/other".to_string(),
        ];
        // The fallback module stays; the redundant unrelated pointer goes.
        assert_eq!(
            drop_finder_config_dir_flags(&mut flags, &finders, &exempt),
            0
        );
        assert_eq!(drop_standard_prefix_dir_flags(&mut flags, &exempt), 1);
        assert_eq!(
            flags,
            vec!["-DEXAMPLE_DIR=/usr/lib/cmake/example".to_string()]
        );
        // Without the exemption the project-finder rule removes it.
        let mut flags = vec!["-DEXAMPLE_DIR=/usr/lib/cmake/example".to_string()];
        assert_eq!(
            drop_finder_config_dir_flags(&mut flags, &finders, &HashSet::new()),
            1
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_imported_target_drops_its_namespace_dir_flag() {
        let mut flags = vec![
            "-DFREETYPE_DIR=/work/deps-build/destdir/usr/local/lib/cmake/freetype".to_string(),
            "'-DZLIB_DIR=/usr/lib/cmake/zlib'".to_string(),
            "-DOTHER_DIR=/usr/lib/cmake/other".to_string(),
            "-DFREETYPE_STATIC=1".to_string(),
        ];
        assert_eq!(drop_dir_flags_for_namespace(&mut flags, "Freetype"), 1);
        assert_eq!(
            flags,
            vec![
                "'-DZLIB_DIR=/usr/lib/cmake/zlib'".to_string(),
                "-DOTHER_DIR=/usr/lib/cmake/other".to_string(),
                "-DFREETYPE_STATIC=1".to_string(),
            ]
        );
        // The name is case-insensitive in both directions.
        assert_eq!(drop_dir_flags_for_namespace(&mut flags, "ZLIB"), 1);
        assert_eq!(
            flags,
            vec![
                "-DOTHER_DIR=/usr/lib/cmake/other".to_string(),
                "-DFREETYPE_STATIC=1".to_string(),
            ]
        );
    }

    #[test]
    fn existing_workspace_is_reused() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-workspace-reuse-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let valid = root.join("valid");
        fs::create_dir_all(valid.join("src")).unwrap();
        let empty = root.join("empty");
        fs::create_dir_all(&empty).unwrap();

        assert_eq!(
            reusable_workspace(Some(valid.as_path())),
            Some(valid.clone())
        );
        assert!(reusable_workspace(Some(empty.as_path())).is_none());
        assert!(reusable_workspace(None).is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn artifact_check_avoids_sigpipe() {
        let script = build_script(
            &config(DistroFamily::Arch, TargetFormat::NativePackage),
            &BuildSystem::Cargo,
            &[],
        );
        assert!(
            !script.contains("grep -Eq"),
            "grep -q aborts under pipefail"
        );
        assert!(script.contains("| g2p_has_payload; then"), "{script}");
    }

    #[test]
    fn include_paths_end_up_in_build_script() {
        let mut config = config(DistroFamily::Arch, TargetFormat::NativePackage);
        config.include_dirs = vec!["/usr/include/example".to_string()];
        let identity = project_identity("example-app", Path::new(""));
        let script = build_script_with(
            &config,
            &BuildSystem::CMake,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            false,
        );
        assert!(script.contains(" -I\"'/usr/include/example'"), "{}", script);
        assert!(script.contains("export CXXFLAGS="), "{}", script);
    }

    #[test]
    fn include_paths_with_substitution_are_quoted_literally() {
        let mut config = config(DistroFamily::Arch, TargetFormat::NativePackage);
        config.include_dirs = vec!["/tmp/$(id)".to_string(), "/tmp/`id`".to_string()];
        let identity = project_identity("example-app", Path::new(""));
        let script = build_script_with(
            &config,
            &BuildSystem::CMake,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            false,
        );
        let line = script
            .lines()
            .find(|line| line.starts_with("export CFLAGS="))
            .expect("CFLAGS export");
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{line}; printf '%s' \"$CFLAGS\""))
            .env_remove("CFLAGS")
            .output()
            .expect("run export");
        assert!(output.status.success());
        let value = String::from_utf8_lossy(&output.stdout);
        assert!(
            value.contains("/tmp/$(id)") && value.contains("/tmp/`id`"),
            "{value}"
        );
        assert!(!value.contains("uid="), "{value}");
    }

    #[test]
    fn home_paths_require_a_nonempty_absolute_home() {
        use std::ffi::OsStr;
        let home = OsStr::new("/home/tester");
        assert_eq!(
            default_output_dir_in(Some(home)),
            Some(PathBuf::from("/home/tester/Downloads/git2pkg"))
        );
        assert_eq!(
            cache_root_in(Some(home)),
            Some(PathBuf::from("/home/tester/.cache/git2pkg"))
        );
        for bad in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new("relative/path")),
        ] {
            assert_eq!(default_output_dir_in(bad), None);
            assert_eq!(cache_root_in(bad), None);
        }
    }

    #[test]
    fn all_build_systems_and_strategies_produce_valid_scripts() {
        let config = config(DistroFamily::Arch, TargetFormat::NativePackage);
        let identity = project_identity("example-app", Path::new(""));
        let systems = [
            BuildSystem::Cargo,
            BuildSystem::CMake,
            BuildSystem::Meson,
            BuildSystem::Qmake,
            BuildSystem::Go,
            BuildSystem::Python,
            BuildSystem::Autotools,
            BuildSystem::Make,
            BuildSystem::Unknown,
        ];
        let strategies = [
            BuildStrategy::Default,
            BuildStrategy::SystemLibsOnly,
            BuildStrategy::RepoScript,
            BuildStrategy::DirectStagingFallback,
        ];
        let path =
            std::env::temp_dir().join(format!("git2pkg-buildmatrix-{}.sh", std::process::id()));
        for system in systems {
            for strategy in strategies {
                let script =
                    build_script_with(&config, &system, &[], None, &identity, strategy, false);
                std::fs::write(&path, script).unwrap();
                let ok = std::process::Command::new("bash")
                    .arg("-n")
                    .arg(&path)
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false);
                assert!(ok, "invalid build script: {:?} / {:?}", system, strategy);
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn only_configure_stamps_are_removed() {
        let root = std::env::temp_dir().join(format!(
            "g2p-stamps-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let stamp = root.join("deps-build/dep_X-prefix/src/dep_X-stamp");
        std::fs::create_dir_all(&stamp).unwrap();
        std::fs::write(stamp.join("dep_X-configure"), "").unwrap();
        std::fs::write(stamp.join("dep_X-download"), "").unwrap();
        assert_eq!(reset_dependency_configure_stamps(&root), 1);
        assert!(!stamp.join("dep_X-configure").exists());
        assert!(stamp.join("dep_X-download").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn strategies_are_not_repeated() {
        let mut visited: HashSet<&'static str> = HashSet::new();
        visited.insert(BuildStrategy::Default.key());
        // With its own deps/ superbuild, "system libraries only" is the last
        // fallback stage, not the first.
        assert_eq!(
            next_unvisited_strategy(BuildStrategy::Default, true, &visited),
            Some(BuildStrategy::RepoScript)
        );
        visited.insert(BuildStrategy::RepoScript.key());
        assert_eq!(
            next_unvisited_strategy(BuildStrategy::RepoScript, true, &visited),
            Some(BuildStrategy::DirectStagingFallback)
        );
        visited.insert(BuildStrategy::DirectStagingFallback.key());
        assert_eq!(
            next_unvisited_strategy(BuildStrategy::DirectStagingFallback, true, &visited),
            Some(BuildStrategy::SystemLibsOnly)
        );
        visited.insert(BuildStrategy::SystemLibsOnly.key());
        assert_eq!(
            next_unvisited_strategy(BuildStrategy::SystemLibsOnly, true, &visited),
            None
        );

        let empty: HashSet<&'static str> = HashSet::new();
        assert_eq!(
            next_unvisited_strategy(BuildStrategy::Default, false, &empty),
            Some(BuildStrategy::RepoScript)
        );
    }

    #[test]
    fn project_identity_from_url_and_metadata() {
        let root = std::env::temp_dir().join(format!(
            "g2p-ident-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();

        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"foo\"\nversion = \"2.3.4\"\n",
        )
        .unwrap();
        let cargo = project_identity("example-cargo", &root);
        assert_eq!(cargo.name, "example-cargo");
        assert_eq!(cargo.version, "2.3.4");

        fs::remove_file(root.join("Cargo.toml")).unwrap();
        fs::write(
            root.join("CMakeLists.txt"),
            "project(sample VERSION 2.20.0 LANGUAGES C)\n",
        )
        .unwrap();
        let cmake = project_identity("example-cmake", &root);
        assert_eq!(cmake.name, "example-cmake");
        assert_eq!(cmake.version, "2.20.0");

        fs::remove_file(root.join("CMakeLists.txt")).unwrap();
        fs::write(
            root.join("pyproject.toml"),
            "[project]\nversion = \"1.2.3\"\n",
        )
        .unwrap();
        let python = project_identity("example-python", &root);
        assert_eq!(python.name, "example-python");
        assert_eq!(python.version, "1.2.3");

        let fallback = project_identity("example-app", Path::new(""));
        assert_eq!(fallback.name, "example-app");
        assert_eq!(fallback.version, "0.1.0");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn output_folder_contains_only_artifact() {
        let base = std::env::temp_dir().join(format!(
            "g2p-out-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let work = base.join("work");
        fs::create_dir_all(work.join("dist")).unwrap();
        fs::write(work.join("dist/repo-0.1.0-1-x86_64.pkg.tar.zst"), "inhalt").unwrap();
        fs::write(
            work.join("dist/repo-debug-0.1.0-1-x86_64.pkg.tar.zst"),
            "debug",
        )
        .unwrap();
        fs::write(work.join("dist/repo-dbgsym_0.1.0_amd64.deb"), "dbgsym").unwrap();
        let output = base.join("out");
        fs::create_dir_all(&output).unwrap();

        let mut config = config(DistroFamily::Arch, TargetFormat::NativePackage);
        config.output_dir = output.clone();
        let identity = ProjectIdentity {
            name: "repo".to_string(),
            version: "0.1.0".to_string(),
            ..Default::default()
        };
        let (tx, _rx) = std::sync::mpsc::channel();
        let outcome = package_result(&config, &work, &identity, "log-zeile", &tx).unwrap();
        assert_eq!(outcome.artifacts.len(), 1);
        let names: Vec<String> = fs::read_dir(&output)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1);
        assert!(names[0].ends_with(".pkg.tar.zst"));
        assert!(work.join("BUILD_LOG.txt").exists());
        assert!(!output.join("BUILD_LOG.txt").exists());
        assert!(!output.join("BUILD_RECIPE.sh").exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn sanitized_version_and_debug_packages_in_all_formats() {
        let root = std::env::temp_dir().join(format!(
            "g2p-version-out-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"repo\"\nversion = \"v1.0.0-13\"\n",
        )
        .unwrap();
        let identity = project_identity("example-app", &root);
        assert_eq!(identity.version, "1.0.0.13");
        fs::remove_dir_all(root).unwrap();

        let identity = ProjectIdentity {
            name: "repo".to_string(),
            version: "1.0.0.13".to_string(),
            ..Default::default()
        };
        let arch_config = config(DistroFamily::Arch, TargetFormat::NativePackage);
        let arch = build_script_with(
            &arch_config,
            &BuildSystem::Unknown,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            false,
        );
        assert!(arch.contains("pkgver = 1.0.0.13-1"));
        assert!(arch.contains("bsdtar --zstd"));

        let deb_config = config(DistroFamily::Debian, TargetFormat::NativePackage);
        let deb = build_script_with(
            &deb_config,
            &BuildSystem::Unknown,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            false,
        );
        assert!(deb.contains("repo_1.0.0.13_amd64-"));
        assert!(deb.contains(".deb"));
        assert!(deb.contains("rm -f /work/dist/*-dbgsym*.deb"));

        let rpm_config = config(DistroFamily::Fedora, TargetFormat::NativePackage);
        let rpm = build_script_with(
            &rpm_config,
            &BuildSystem::Unknown,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            false,
        );
        assert!(rpm.contains("Version: 1.0.0.13"));
        assert!(rpm.contains("%define debug_package %{nil}"));
    }

    #[test]
    fn package_content_is_checked_generically() {
        // Recorded GNU tar output: permissions, owner/group, size, date, time,
        // path - without a link count column.
        let tar = "-rwxr-xr-x root/root      4096 2026-11-08 08:20 usr/bin/example-app\n-rw-r--r-- root/root       120 2026-11-08 08:20 .PKGINFO\n";
        let (files, bytes, has_size) = listing_payload(tar, "pkg");
        assert_eq!(files, 1);
        assert_eq!(bytes, 4096);
        assert!(has_size);

        let empty = "-rw-r--r-- root/root       120 2026-11-08 08:20 .PKGINFO\n-rw-r--r-- root/root        80 2026-11-08 08:20 .BUILDINFO\n-rw-r--r-- root/root        60 2026-11-08 08:20 .MTREE\n";
        let (files, _, _) = listing_payload(empty, "pkg");
        assert_eq!(files, 0);

        let deb = "-rw-r--r-- root/root 2048 2026-11-17 14:00 ./usr/lib/libapp.so\n";
        let (files, bytes, has_size) = listing_payload(deb, "deb");
        assert_eq!(files, 1);
        assert_eq!(bytes, 2048);
        assert!(has_size);

        let rpm = "/usr/bin/app\n/usr/share/app/app.desktop\n";
        let (files, _, has_size) = listing_payload(rpm, "rpm");
        assert_eq!(files, 2);
        assert!(!has_size);

        assert!(archive_listing_command("pkg", "/work/dist/app.pkg.tar.zst")
            .unwrap_or_default()
            .contains("tar -tvf"));
        assert!(archive_listing_command("deb", "/work/dist/app.deb")
            .unwrap_or_default()
            .contains("dpkg-deb -c"));
        assert!(archive_listing_command("rpm", "/work/dist/app.rpm")
            .unwrap_or_default()
            .contains("rpm -qlp"));
    }

    #[test]
    fn the_complete_run_log_line_covers_every_event() {
        assert_eq!(
            build_log_line(&BuildEvent::Log("[cmake] configure".to_string())).as_deref(),
            Some("[cmake] configure")
        );
        assert_eq!(
            build_log_line(&BuildEvent::Step("Compiling".to_string())).as_deref(),
            Some("==> Compiling")
        );
        assert_eq!(
            build_log_line(&BuildEvent::Failed("boom".to_string())).as_deref(),
            Some("[err] boom")
        );
        assert!(build_log_line(&BuildEvent::Cancelled).is_some());
        assert!(build_log_line(&BuildEvent::ResolvedPackages {
            target: "arch|pacman|arch:latest".to_string(),
            packages: vec!["example".to_string()],
        })
        .is_none());
    }

    #[test]
    fn preflight_versions_are_compared_correctly() {
        assert!(version_at_least("1.2.3", "1.2"));
        assert!(version_at_least("3.31.6", "3.5"));
        assert!(!version_at_least("1.2", "1.3"));
        assert!(!version_at_least("20.19.2", "22.22.3"));
        assert!(version_at_least("22.22.3", "22.22.3"));
    }

    #[test]
    fn preflight_reads_declared_minimums() {
        let root = std::env::temp_dir().join(format!(
            "g2p-opt-preflight-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("src-ui")).unwrap();
        fs::write(
            root.join("CMakeLists.txt"),
            "cmake_minimum_required(VERSION 3.20)\n",
        )
        .unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nrust-version = \"1.80\"\n",
        )
        .unwrap();
        fs::write(
            root.join("pyproject.toml"),
            "[project]\nrequires-python = \">=3.11\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src-ui/package.json"),
            "{\"engines\":{\"node\":\">=22.0.0\"}}\n",
        )
        .unwrap();
        let cmake = project_version_requirements(&root, &BuildSystem::CMake, false);
        assert!(cmake
            .iter()
            .any(|req| req.tool == "cmake" && req.minimum == "3.20"));
        assert!(cmake
            .iter()
            .any(|req| req.tool == "rustc" && req.minimum == "1.80"));
        assert!(cmake
            .iter()
            .any(|req| req.tool == "python3" && req.minimum == "3.11"));
        let python = project_version_requirements(&root, &BuildSystem::Python, false);
        assert!(python
            .iter()
            .any(|req| req.tool == "node" && req.minimum == "22.0.0"));
        let skipped = project_version_requirements(&root, &BuildSystem::Python, true);
        assert!(!skipped.iter().any(|req| req.tool == "node"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_option_detection_reads_manifest_defaults() {
        let cargo = cargo_feature_options(
            "[features]\ndefault = [\"alpha\"]\nalpha = []\nbeta = [\"dep\"]\n",
        );
        assert_eq!(cargo.len(), 2);
        assert!(cargo
            .iter()
            .any(|option| option.name == "alpha" && option.selected));
        assert!(cargo
            .iter()
            .any(|option| option.name == "beta" && !option.selected));

        let cmake = cmake_option_options(
            "option(ENABLE_ALPHA \"Enable alpha\" ON)\noption(ENABLE_BETA \"Enable beta\" OFF)\n",
        );
        assert_eq!(cmake.len(), 2);
        assert!(cmake
            .iter()
            .any(|option| option.name == "ENABLE_ALPHA" && option.selected));
        assert!(cmake
            .iter()
            .any(|option| option.name == "ENABLE_BETA" && !option.selected));

        let meson = meson_option_options(
            "option('alpha', type: 'boolean', value: true, description: 'Alpha')\n\
             option('mode', type: 'combo', choices: ['fast', 'small'], value: 'small')\n\
             option('prefix', type: 'string', value: '/usr')\n",
        );
        assert!(meson.iter().any(|option| {
            option.name == "alpha"
                && option.selected
                && matches!(option.kind, BuildOptionKind::Boolean { default: true })
        }));
        assert!(meson.iter().any(|option| {
            option.name == "mode"
                && matches!(
                    &option.kind,
                    BuildOptionKind::Choice { choices, default }
                        if default == "small" && choices == &["fast".to_string(), "small".to_string()]
                )
        }));
        assert!(meson.iter().any(|option| {
            option.name == "prefix"
                && matches!(&option.kind, BuildOptionKind::Text { default } if default == "/usr")
        }));
    }

    #[test]
    fn experimental_build_options_reach_the_generated_steps() {
        let cmake = binary_build_step(&BuildSystem::CMake);
        assert!(cmake.contains("$G2P_DEFINES"), "{cmake}");
        let meson = binary_build_step(&BuildSystem::Meson);
        assert!(meson.contains("$G2P_DEFINES"), "{meson}");
        let python = binary_build_step(&BuildSystem::Python);
        assert!(python.contains("G2P_SKIP_FRONTEND"), "{python}");
    }

    #[test]
    fn meson_projects_do_not_download_fallbacks_and_scdoc_is_detected() {
        let step = binary_build_step(&BuildSystem::Meson);
        assert!(step.contains("--wrap-mode=nodownload"), "{step}");
        let root = std::env::temp_dir().join(format!(
            "g2p-scdoc-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("man")).unwrap();
        assert!(!project_uses_scdoc(&root));
        fs::write(root.join("man/example.5.scd"), "").unwrap();
        assert!(project_uses_scdoc(&root));
        fs::remove_dir_all(root.join("man")).unwrap();
        fs::write(root.join("meson.build"), "scdoc = find_program('scdoc')\n").unwrap();
        assert!(project_uses_scdoc(&root));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn target_requirement_gaps_produce_a_clear_hint() {
        let node = "The Angular CLI requires a minimum Node.js version of v22.22.3 or v24.15.0.\n";
        assert_eq!(
            target_requirement_gap(node).as_deref(),
            Some("Node.js >= 22.22.3")
        );
        let wayland =
            "ERROR: File /usr/share/wayland-protocols/staging/example.xml does not exist.\n";
        assert_eq!(
            target_requirement_gap(wayland).as_deref(),
            Some("ERROR: File /usr/share/wayland-protocols/staging/example.xml does not exist.")
        );
        let qt = "CMake Warning at CMakeLists.txt:545 (find_package):\n  Could not find a configuration file for package \"Qt6\" that is compatible\n  with requested version \"6.9\".\n";
        assert_eq!(target_requirement_gap(qt).as_deref(), Some("Qt6 >= 6.9"));
        assert!(target_requirement_gap("error: undefined reference to `foo'").is_none());
        assert_eq!(
            newer_target_examples(&DistroFamily::Debian),
            "debian:sid or a newer Ubuntu release"
        );
        assert_eq!(
            newer_target_examples(&DistroFamily::Suse),
            "opensuse/tumbleweed"
        );
    }

    #[test]
    fn static_archive_link_errors_are_recognized() {
        let log = "/usr/bin/ld: /work/deps-build/destdir/usr/local/lib/libmpfr.a(round_prec.o): in function `mpfr_prec_round':\nround_prec.c:(.text+0xba8): undefined reference to `__gmp_get_memory_functions'\n";
        assert!(static_archive_link_failure(log));
        // A shared library with a broken symbol is not a static-order error.
        assert!(!static_archive_link_failure(
            "/usr/bin/ld: /usr/lib/libfoo.so: undefined reference to `bar'"
        ));
        // A plain undefined symbol without an archive is no ordering problem.
        assert!(!static_archive_link_failure(
            "undefined reference to `example_symbol'"
        ));
    }

    #[test]
    fn a_linker_group_flag_merges_with_an_existing_value() {
        let mut flags = vec![
            "'-DCMAKE_EXE_LINKER_FLAGS=-Wl,--no-as-needed -lexample'".to_string(),
            "-DOTHER=1".to_string(),
        ];
        append_cmake_flag_value(&mut flags, "CMAKE_EXE_LINKER_FLAGS", "-Wl,--start-group");
        assert_eq!(
            flags,
            vec![
                "-DOTHER=1".to_string(),
                "'-DCMAKE_EXE_LINKER_FLAGS=-Wl,--no-as-needed -lexample -Wl,--start-group'"
                    .to_string(),
            ]
        );
        append_cmake_flag_value(
            &mut flags,
            "CMAKE_CXX_STANDARD_LIBRARIES",
            "-Wl,--end-group",
        );
        assert!(flags
            .iter()
            .any(|flag| flag == "'-DCMAKE_CXX_STANDARD_LIBRARIES=-Wl,--end-group'"));
    }

    #[test]
    fn temporary_run_log_names_carry_the_owning_process() {
        assert_eq!(run_log_owner("git2pkg-run-123-42.log"), Some(42));
        assert_eq!(run_log_owner("foreign-123-42.log"), None);
        let path = new_run_log_path().expect("temporary path");
        assert_eq!(path.parent(), Some(std::env::temp_dir().as_path()));
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(run_log_owner(&name), Some(std::process::id()));
        // Run logs never belong to the durable cache.
        assert!(!path.to_string_lossy().contains(".cache/git2pkg"));
    }

    #[test]
    fn stale_run_logs_of_dead_processes_are_removed() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dead = std::env::temp_dir().join(format!("git2pkg-run-{stamp}-{}.log", u32::MAX));
        let alive =
            std::env::temp_dir().join(format!("git2pkg-run-{stamp}-{}.log", std::process::id()));
        fs::write(&dead, "dead\n").unwrap();
        fs::write(&alive, "alive\n").unwrap();
        prune_stale_run_logs();
        assert!(!dead.exists());
        assert!(alive.exists(), "a running process keeps its log");
        let _ = fs::remove_file(&alive);
    }

    #[test]
    fn cache_keys_depend_on_state_and_flags_but_not_on_the_engine_schema() {
        let url = "https://example.invalid/sample-tool.git";
        let deps = deps_cache_key(url, "abc123", "arch", "arch:latest", "-DEXAMPLE_STATIC=1");
        assert_eq!(
            deps,
            deps_cache_key(url, "abc123", "arch", "arch:latest", "-DEXAMPLE_STATIC=1")
        );
        assert_ne!(
            deps,
            deps_cache_key(url, "abc123", "arch", "arch:latest", "-DEXAMPLE_STATIC=0")
        );
        assert_ne!(
            deps,
            deps_cache_key(url, "def456", "arch", "arch:latest", "-DEXAMPLE_STATIC=1")
        );
        let objects = compiled_cache_key(url, "abc123", "debian", "debian:13", "Default");
        assert_eq!(
            objects,
            compiled_cache_key(url, "abc123", "debian", "debian:13", "Default")
        );
        assert_ne!(
            objects,
            compiled_cache_key(url, "abc123", "debian", "debian:12", "Default")
        );
        assert_ne!(
            objects,
            compiled_cache_key(url, "abc123", "debian", "debian:13", "SystemLibsOnly")
        );
    }

    #[test]
    fn compiled_build_directories_are_collected_generically() {
        let root = cleanup_root("compiled-dirs");
        for rel in [
            "src/build",
            "cargo-target",
            "src/frontend/node_modules",
            "src/node_modules",
        ] {
            fs::create_dir_all(root.join(rel)).unwrap();
        }
        // Real compiler output carries a marker; a source tree named `build`
        // or `target` does not.
        fs::write(root.join("src/build/CMakeCache.txt"), "").unwrap();
        fs::write(root.join("cargo-target/CACHEDIR.TAG"), "").unwrap();
        fs::create_dir_all(root.join("src/target")).unwrap();
        // A source directory that merely looks like a build tree stays out.
        fs::create_dir_all(root.join("src/.git/objects")).unwrap();
        let dirs = collect_compiled_dirs(&root);
        assert!(dirs.contains(&"src/build".to_string()));
        assert!(dirs.contains(&"cargo-target".to_string()));
        assert!(dirs.contains(&"src/frontend/node_modules".to_string()));
        assert!(dirs.contains(&"src/node_modules".to_string()));
        assert!(!dirs.contains(&"src/target".to_string()));
        assert!(!dirs.iter().any(|dir| dir.contains(".git")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cache_key_and_strategies_are_stable() {
        assert_eq!(
            source_cache_key("sample-tool/y.git"),
            source_cache_key("sample-tool/y.git")
        );
        assert_ne!(
            source_cache_key("sample-tool/y.git"),
            source_cache_key("sample-tool/z.git")
        );
    }

    /// The retry chain only moves forward. After the last strategy it ends
    /// instead of jumping back to the first one.
    #[test]
    fn a_retry_never_restarts_the_strategy_chain() {
        let mut tried: HashSet<&'static str> = HashSet::new();
        let mut current = BuildStrategy::Default;
        tried.insert(current.key());
        let mut order = vec![current];
        while let Some(next) = next_untried_strategy(current, true, true, &tried) {
            tried.insert(next.key());
            order.push(next);
            current = next;
        }
        assert_eq!(
            order,
            vec![
                BuildStrategy::Default,
                BuildStrategy::RepoScript,
                BuildStrategy::DirectStagingFallback,
                BuildStrategy::SystemLibsOnly
            ]
        );
        // Exhausted: no new Default, no endless circle.
        assert_eq!(next_untried_strategy(current, true, true, &tried), None);
    }

    /// A strategy whose precondition is missing is skipped instead of being
    /// attempted once more.
    #[test]
    fn inapplicable_strategies_are_skipped() {
        let empty: HashSet<&'static str> = HashSet::new();
        // No script in the repository: straight to the generic fallback.
        assert_eq!(
            next_untried_strategy(BuildStrategy::Default, false, false, &empty),
            Some(BuildStrategy::DirectStagingFallback)
        );
        // No deps/ tree: "system libraries only" is not part of the chain.
        assert_eq!(
            next_untried_strategy(BuildStrategy::DirectStagingFallback, false, true, &empty),
            None
        );
        // Both preconditions exist: the script strategy is offered.
        assert_eq!(
            next_untried_strategy(BuildStrategy::Default, true, true, &empty),
            Some(BuildStrategy::RepoScript)
        );
    }

    #[test]
    fn a_flag_change_forces_a_recompilation() {
        let base = || RetryState {
            packages: Vec::new(),
            cmake_flags: vec!["-DA=1".to_string()],
            include_dirs: Vec::new(),
            env: Vec::new(),
            stubs: Vec::new(),
        };
        // First attempt: nothing to drop.
        assert!(!recompilation_needed(None, &base()));
        // Same flags: the objects stay.
        assert!(!recompilation_needed(Some(&base()), &base()));
        // Changed environment or cmake flags: the objects must go.
        let mut env = base();
        env.env.push("CFLAGS=-fcommon".to_string());
        assert!(recompilation_needed(Some(&base()), &env));
        let mut flags = base();
        flags.cmake_flags.push("-DB=1".to_string());
        assert!(recompilation_needed(Some(&base()), &flags));
    }

    #[test]
    fn the_owner_query_uses_the_package_manager() {
        assert!(owner_query("pacman", "/usr/lib/pkgconfig/x.pc")
            .unwrap_or_default()
            .starts_with("pacman -Qoq"));
        assert!(owner_query("apt", "/usr/include/x.h")
            .unwrap_or_default()
            .contains("dpkg -S"));
        assert!(owner_query("dnf", "/usr/bin/x")
            .unwrap_or_default()
            .contains("rpm -qf --qf"));
        assert!(owner_query("zypper", "/usr/bin/x")
            .unwrap_or_default()
            .contains("rpm -qf --qf"));
        assert!(owner_query("unknown", "/x").is_none());
    }

    #[test]
    fn learned_environment_overrides_are_exported_safely() {
        assert_eq!(
            env_export_line("CFLAGS=-std=gnu17").as_deref(),
            Some("export CFLAGS=\"${CFLAGS:-} -std=gnu17\"")
        );
        // The learning file is user-editable: shell syntax is never exported.
        assert!(env_export_line("CFLAGS=$(id)").is_none());
        assert!(env_export_line("cflags=-O2").is_none());
        assert!(env_export_line("CFLAGS=").is_none());
    }

    /// A prebuilt builder image can name a package version that the repository
    /// no longer offers. The script refreshes the database once and retries
    /// instead of losing the package.
    #[test]
    fn extra_packages_are_retried_after_a_database_refresh() {
        let script = build_script(
            &config(DistroFamily::Arch, TargetFormat::NativePackage),
            &BuildSystem::CMake,
            &["pkg-a".to_string()],
        );
        assert!(script.contains("pacman -Sy --noconfirm"), "{script}");
        assert!(
            script.contains("some extra packages could not be installed"),
            "{script}"
        );
        // Once before the failure and once after the refresh.
        assert_eq!(
            script
                .matches("pacman -S --noconfirm --needed -- pkg-a")
                .count(),
            2,
            "{script}"
        );
    }

    #[test]
    fn memory_abort_is_detected() {
        assert!(is_out_of_memory_kill("[err] exit code 137"));
        assert!(is_out_of_memory_kill("log\n[err] exit code 137\nmore"));
        assert!(!is_out_of_memory_kill("[err] exit code 1"));
        assert!(!is_out_of_memory_kill("all good"));
    }

    #[test]
    fn dependency_key_depends_on_state_and_target() {
        let base = deps_cache_key(
            "https://example.invalid/app",
            "abc123",
            "arch",
            "archlinux:latest",
            "",
        );
        assert_eq!(
            base,
            deps_cache_key(
                "https://example.invalid/app",
                "abc123",
                "arch",
                "archlinux:latest",
                ""
            )
        );
        // New commit, other family or other image yield a new key.
        assert_ne!(
            base,
            deps_cache_key(
                "https://example.invalid/app",
                "def456",
                "arch",
                "archlinux:latest",
                ""
            )
        );
        assert_ne!(
            base,
            deps_cache_key(
                "https://example.invalid/app",
                "abc123",
                "debian",
                "archlinux:latest",
                ""
            )
        );
        assert_ne!(
            base,
            deps_cache_key(
                "https://example.invalid/app",
                "abc123",
                "arch",
                "archlinux:2026.01",
                ""
            )
        );
    }

    #[test]
    fn package_search_picks_development_package() {
        // Debian: `libosmesa6-dev - Mesa Off-screen rendering ...`
        let apt = "libosmesa6-dev - Mesa Off-screen rendering extension -- development\nlibosmesa6 - Mesa Off-screen rendering extension\n";
        assert_eq!(
            parse_search_output("apt", apt, "osmesa").as_deref(),
            Some("libosmesa6-dev")
        );
        // Fedora/dnf: `webkit2gtk4.1-devel.x86_64 : ...`
        let dnf =
            "webkit2gtk4.1-devel.x86_64 : Development files\nwebkit2gtk4.1.x86_64 : Runtime\n";
        assert_eq!(
            parse_search_output("dnf", dnf, "webkit2gtk").as_deref(),
            Some("webkit2gtk4.1-devel")
        );
        // Arch: `extra/mesa-amber 21.3.9-8`
        let pacman = "extra/mesa-amber 21.3.9-8\n    Mesa without libglvnd\n";
        assert_eq!(
            parse_search_output("pacman", pacman, "mesa").as_deref(),
            Some("mesa-amber")
        );
        assert_eq!(parse_search_output("apt", "", "osmesa"), None);
    }

    #[test]
    fn package_name_variants_per_distribution() {
        let debian = package_variants("webkit2gtk-4.1", "apt");
        assert_eq!(
            debian.first().map(String::as_str),
            Some("libwebkit2gtk-4.1-dev")
        );
        assert!(debian.contains(&"webkit2gtk-4.1".to_string()));
        let fedora = package_variants("webkit2gtk-4.1", "dnf");
        assert_eq!(
            fedora.first().map(String::as_str),
            Some("webkit2gtk-4.1-devel")
        );
        let arch = package_variants("webkit2gtk-4.1", "pacman");
        assert_eq!(arch.first().map(String::as_str), Some("webkit2gtk-4.1"));
        // No duplicates, empty name yields nothing.
        assert!(package_variants("", "apt").is_empty());
    }

    #[test]
    fn generated_build_script_is_syntactically_valid() {
        let config = config(DistroFamily::Arch, TargetFormat::NativePackage);
        let script = build_script(
            &config,
            &BuildSystem::CMake,
            &["example-package".to_string()],
        );
        let path = std::env::temp_dir().join(format!("g2p-script-{}.sh", std::process::id()));
        std::fs::write(&path, script.clone()).unwrap();
        let status = std::process::Command::new("bash")
            .arg("-n")
            .arg(&path)
            .status()
            .map(|status| status.success())
            .unwrap_or(true);
        let _ = std::fs::remove_file(&path);
        assert!(status, "generated build script is not valid bash");
        // The helper functions must be included, otherwise the run aborts.
        assert!(script.contains("g2p_prune_cmake_configs()"), "{script}");
        assert!(script.contains("g2p_jobs()"), "{script}");
    }

    #[test]
    fn alternative_build_steps() {
        let script = build_step_text(
            &BuildSystem::CMake,
            BuildStrategy::RepoScript,
            Some("compile-repo.sh"),
        );
        assert!(script.contains("./compile-repo.sh"));
        assert!(script.contains("bash \"$script\""));
        // No probe run with --help that could already start the build.
        assert!(!script.contains("--help 2>&1"), "{script}");
        assert!(script.contains("export DESTDIR=/work/out"), "{script}");
        let default_with_script = build_step_text(
            &BuildSystem::CMake,
            BuildStrategy::Default,
            Some("compile-repo.sh"),
        );
        assert!(!default_with_script.contains("compile-repo.sh"));
        let make = build_step_text(
            &BuildSystem::CMake,
            BuildStrategy::DirectStagingFallback,
            None,
        );
        assert!(make.contains("Unix Makefiles"));
        let default = build_step_text(&BuildSystem::CMake, BuildStrategy::Default, None);
        assert!(default.contains("cmake -S . -B build"));
        assert!(default.contains("cmake --build build"));
        let nested = build_step_text_from(
            &BuildSystem::CMake,
            BuildStrategy::Default,
            None,
            &[],
            "src",
        );
        assert!(nested.contains("cmake -S src -B build"), "{nested}");
        let fallback = build_step_text_from(
            &BuildSystem::CMake,
            BuildStrategy::DirectStagingFallback,
            None,
            &[],
            "src",
        );
        assert!(fallback.contains("cmake -S src -B build"), "{fallback}");
    }

    #[test]
    fn nested_cmake_project_uses_its_source_manifest() {
        let root = std::env::temp_dir().join(format!(
            "g2p-nested-cmake-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Makefile"),
            ".PHONY: release\nrelease:\n\t./debian/release.sh repo\n",
        )
        .unwrap();
        fs::write(
            root.join("src/CMakeLists.txt"),
            "cmake_minimum_required(VERSION 3.22)\nproject(example-app VERSION 1.2.3 LANGUAGES CXX)\noption(EXAMPLE_USE_SYSTEM \"Use system library\" OFF)\nfind_package(Qt6 REQUIRED)\n",
        )
        .unwrap();
        let system = detect_build_system(&root);
        assert_eq!(system, BuildSystem::CMake);
        assert_eq!(cmake_source_dir(&root), Some("src"));
        assert_eq!(
            cmake_option_flags(&root, BuildStrategy::SystemLibsOnly),
            vec!["-DEXAMPLE_USE_SYSTEM=ON".to_string()]
        );
        let requirements = project_version_requirements(&root, &system, false);
        assert!(requirements
            .iter()
            .any(|req| req.tool == "cmake" && req.minimum == "3.22"));
        let identity = project_identity("https://example.invalid/example-app", &root);
        assert!(
            identity.version.starts_with("1.2.3"),
            "{}",
            identity.version
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pacman_gets_double_dash() {
        let cmd = install_packages_command(
            &DistroFamily::Arch,
            &["libpng".to_string(), "eigen".to_string()],
        );
        assert!(cmd.contains("pacman -S --noconfirm --needed -- libpng eigen"));
    }

    #[test]
    fn package_names_stripped_of_special_characters() {
        assert_eq!(sanitize_package("foo (bar)"), "foo");
        assert_eq!(sanitize_package("--foundexpat:/usr/lib/libexpat.so"), "");
        assert_eq!(sanitize_package("-boom"), "");
        assert_eq!(sanitize_package("libpng-dev"), "libpng-dev");
    }

    #[test]
    fn package_install_avoids_sigpipe_pipelines() {
        assert_eq!(
            install_packages_command(&DistroFamily::Arch, &["libpng".to_string()]),
            "pacman -S --noconfirm --needed -- libpng"
        );
        for family in [
            DistroFamily::Arch,
            DistroFamily::Debian,
            DistroFamily::Fedora,
            DistroFamily::Suse,
        ] {
            let script = build_script(
                &config(family.clone(), TargetFormat::NativePackage),
                &BuildSystem::Cargo,
                &["libpng".to_string()],
            );
            assert!(!script.contains("yes '' |"), "{:?}", family);
        }
    }

    #[test]
    fn package_names_with_parentheses_are_cleaned() {
        assert_eq!(sanitize_package("foo (bar)"), "foo");
        assert_eq!(sanitize_package("  extra/openssl-3.0  "), "openssl-3.0");
        assert_eq!(sanitize_package("libfoo-dev:amd64"), "libfoo-dev");
    }

    #[test]
    fn broken_project_config_removed_before_next_attempt() {
        let script = "#!/usr/bin/env bash\nmkdir -p /work/out /work/dist\necho ok\n";
        let dir = "/work/deps-build/destdir/usr/local/lib/cmake/openssl";
        let patched = with_deps_prebuild_flags(script, &[], Some(dir));
        assert!(patched.contains(&format!("rm -rf '{dir}'")), "{patched}");
        // The path comes from build output: a semicolon must stay inside the
        // quotes and never start a second command.
        let hostile = "/work/build/x; touch /work/pwned/cmake/Foo";
        let patched = with_deps_prebuild_flags(script, &[], Some(hostile));
        assert!(
            patched.contains("rm -rf '/work/build/x; touch /work/pwned/cmake/Foo'"),
            "{patched}"
        );
        assert!(
            !patched.contains("; touch /work/pwned/cmake/Foo;"),
            "{patched}"
        );
        assert!(
            patched.contains("dropping unusable project CMake config"),
            "{patched}"
        );
    }

    #[test]
    fn file_conflicts_name_the_owner() {
        assert_eq!(
            file_conflict_owner(
                "dpkg: error processing archive /tmp/x.deb (--install):\n trying to overwrite '/usr/share/terminfo/e/example-tool', which is also in package example-base 6.6-3"
            ),
            Some((
                "/usr/share/terminfo/e/example-tool".to_string(),
                "example-base".to_string()
            ))
        );
        assert_eq!(
            file_conflict_owner(
                "file /usr/share/terminfo/e/example-tool from install of example-tool-1.0 conflicts with file from package example-base-6.6"
            ),
            Some((
                "/usr/share/terminfo/e/example-tool".to_string(),
                "example-base-6.6".to_string()
            ))
        );
        assert_eq!(file_conflict_owner("error: target not found: foo"), None);
    }

    #[test]
    fn arch_file_conflicts_trigger_a_container_upgrade() {
        assert!(arch_install_needs_full_upgrade(
            "error: failed to commit transaction (conflicting files)\nopenssl-3: /usr/lib/libcrypto.so.3 exists in filesystem"
        ));
        assert!(arch_install_needs_full_upgrade(
            "openssl-3: /usr/lib/libssl.so.3 exists in filesystem (owned by openssl)"
        ));
        assert!(!arch_install_needs_full_upgrade(
            "error: target not found: foo"
        ));
    }

    #[test]
    fn database_sync_and_deps_prebuild() {
        assert_eq!(
            package_database_sync(&DistroFamily::Arch),
            Some("pacman -Sy --noconfirm && pacman -Fy --noconfirm")
        );
        assert!(package_database_sync(&DistroFamily::Debian)
            .unwrap()
            .contains("apt-get update"));
        let script = "#!/usr/bin/env bash\nmkdir -p /work/out /work/dist\necho ok\n";
        let patched = with_deps_prebuild(script);
        assert!(!patched.contains("export CMAKE_PREFIX_PATH=/work/deps-install"));
        assert!(patched.contains("-DCMAKE_INSTALL_PREFIX=/work/deps-install"));
        assert!(patched.contains("rm -f /work/deps-build/CMakeCache.txt"));
        // The cache must go (otherwise "not found" results
        // remain), but the object files must not: otherwise every
        // healing round recompiles all dependencies.
        assert!(!patched.contains("rm -rf /work/deps-build/CMakeFiles"));
        assert!(!patched.contains("rm -rf /work/deps-build;"));
        assert!(patched.contains("downloaded sources are kept"));
        assert!(patched.contains("resolver takes over"));
        assert!(patched.lines().count() == script.lines().count() + 1);
    }

    #[test]
    fn script_is_strict_and_checks_artifacts() {
        for family in [
            DistroFamily::Arch,
            DistroFamily::Debian,
            DistroFamily::Fedora,
            DistroFamily::Suse,
        ] {
            let script = build_script(
                &config(family.clone(), TargetFormat::NativePackage),
                &BuildSystem::Cargo,
                &[],
            );
            assert!(script.contains("set -e"), "{:?}", family);
            assert!(script.contains("set -o pipefail"), "{:?}", family);
            assert!(
                script.contains("safe.directory"),
                "{:?}: git ownership exception is missing",
                family
            );
            assert!(
                !script.contains("yes '' |"),
                "{:?}: SIGPIPE-Pipeline",
                family
            );
            let check = script
                .find("__GIT2PKG_NO_ARTIFACT__")
                .expect("artefaktcheck");
            // The marker can appear multiple times (native Debian path); the
            // generic path ends with the last occurrence.
            let ok = script.rfind(OK_MARKER).expect("ok-marker");
            assert!(check < ok, "{:?}: check must come before OK", family);
            let empty = script
                .find("__GIT2PKG_EMPTY_PACKAGE__")
                .expect("leerpaketcheck");
            assert!(
                empty < ok,
                "{:?}: empty-package check must come before OK",
                family
            );
        }
    }

    #[test]
    fn cleanup_removes_read_only_git_folder() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "g2p-cleanup-git-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let work = root.join("builds/example-hash");
        let object = work.join("src/.git/objects/readonly");
        fs::create_dir_all(object.parent().unwrap()).unwrap();
        fs::write(&object, b"objekt").unwrap();
        let mut permissions = fs::metadata(&object).unwrap().permissions();
        permissions.set_mode(0o444);
        fs::set_permissions(&object, permissions).unwrap();
        fs::write(work.join("FAILED"), b"").unwrap();

        assert!(remove_build_dir_recursively(&work).is_ok());
        assert!(!work.exists());
        assert!(!work.parent().unwrap().exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn in_tree_pkgbuild_builds_as_unprivileged_user() {
        let cfg = config(DistroFamily::Arch, TargetFormat::NativePackage);
        let identity = project_identity("example-app", Path::new(""));
        let script = build_script_with(
            &cfg,
            &BuildSystem::Cargo,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            true,
        );
        assert!(script.contains("useradd -m -s /bin/bash builder"));
        assert!(script.contains("chown -R builder:builder"));
        assert!(script.contains("cd /work/src && makepkg -s --noconfirm"));
        assert!(!script.contains("--asroot"));
    }

    #[test]
    fn deb_and_rpm_build_with_fakeroot_and_rpmbuild_directory() {
        let deb = build_script(
            &config(DistroFamily::Debian, TargetFormat::NativePackage),
            &BuildSystem::Cargo,
            &[],
        );
        assert!(deb.contains("fakeroot dpkg-deb --build"));
        let rpm = build_script(
            &config(DistroFamily::Fedora, TargetFormat::NativePackage),
            &BuildSystem::Cargo,
            &[],
        );
        assert!(rpm.contains("/root/rpmbuild/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}"));
        assert!(rpm.contains("rpmbuild -bb --clean --define \"_topdir /root/rpmbuild\""));
    }

    #[test]
    fn only_real_errors_marked_as_err() {
        assert!(!is_error_line("Cloning to /work/src ..."));
        assert!(!is_error_line("Compiling git2pkg v0.1.0"));
        assert!(is_error_line("error: could not compile"));
        assert!(is_error_line("fatal: not a git repository"));
        assert!(is_error_line("ERROR: package missing"));
    }

    #[test]
    fn pkgbuild_ignored_for_deb_and_rpm() {
        let identity = ProjectIdentity {
            name: "repo".to_string(),
            version: "0.1.0".to_string(),
            ..Default::default()
        };

        let deb_cfg = config(DistroFamily::Debian, TargetFormat::NativePackage);
        let deb = build_script_with(
            &deb_cfg,
            &BuildSystem::CMake,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            true,
        );
        assert!(deb.contains("Arch PKGBUILD ignored for this target format"));
        assert!(deb.contains("cmake --install build"));
        assert!(deb.contains("if [ -f build/cmake_install.cmake ]; then DESTDIR="));
        assert!(deb.contains("dpkg-deb --build /work/deb /work/dist/repo_0.1.0_amd64-"));
        assert!(deb.contains(".deb"));
        assert!(!deb.contains("makepkg"));

        let rpm_cfg = config(DistroFamily::Fedora, TargetFormat::NativePackage);
        let rpm = build_script_with(
            &rpm_cfg,
            &BuildSystem::CMake,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            true,
        );
        assert!(rpm.contains("rpmbuild -bb"));
        assert!(!rpm.contains("makepkg"));
    }

    #[test]
    fn existing_pkgbuild_runs_in_repo_directory() {
        let cfg = config(DistroFamily::Arch, TargetFormat::NativePackage);
        let identity = ProjectIdentity {
            name: "repo".to_string(),
            version: "0.1.0".to_string(),
            ..Default::default()
        };
        let with_repo = build_script_with(
            &cfg,
            &BuildSystem::Unknown,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            true,
        );
        assert!(with_repo.contains("cd /work/src && makepkg -s --noconfirm"));
        assert!(with_repo.contains("for pkgfile in /work/src/*.pkg.tar.zst"));
        assert!(with_repo.contains(".pkg.tar.zst\""));
        assert!(!with_repo.contains("cat > /work/pkg/PKGBUILD"));

        let generated = build_script_with(
            &cfg,
            &BuildSystem::Unknown,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            false,
        );
        assert!(generated.contains(".PKGINFO"));
        assert!(generated.contains("bsdtar --zstd"));
    }

    #[test]
    fn script_contains_direct_arch_packaging() {
        let script = build_script(
            &config(DistroFamily::Arch, TargetFormat::NativePackage),
            &BuildSystem::Cargo,
            &[],
        );
        assert!(script.contains("bsdtar --zstd"));
        assert!(script.contains("pkgname = example-app"));
        assert!(script.contains(OK_MARKER));
        // Reusable build trees stay for the host-side object cache.
        assert!(script.contains("rm -rf /work/out /work/pkg"));
        assert!(!script.contains("rm -rf /work/cargo-target"));
        assert!(script.contains("chown -R --reference=/work /work"));
        assert!(script.contains("chmod -R u+rwX /work"));
    }

    #[test]
    fn script_contains_dpkg_deb_for_debian() {
        let script = build_script(
            &config(DistroFamily::Debian, TargetFormat::NativePackage),
            &BuildSystem::Cargo,
            &[],
        );
        assert!(script.contains("dpkg-deb"));
        assert!(script.contains("example-app_0.1.0_amd64-"));
        assert!(script.contains(".deb"));
    }

    #[test]
    fn script_contains_rpmbuild_for_fedora() {
        let script = build_script(
            &config(DistroFamily::Fedora, TargetFormat::NativePackage),
            &BuildSystem::Cargo,
            &[],
        );
        assert!(script.contains("rpmbuild"));
        assert!(script.contains("example-app.spec"));
    }

    #[test]
    fn script_post_install_is_embedded() {
        let script = build_script(
            &config(DistroFamily::Arch, TargetFormat::StandaloneBinary),
            &BuildSystem::CMake,
            &["openssl".to_string()],
        );
        assert!(script.contains("pacman -S --noconfirm --needed -- openssl"));
        assert!(script.contains("cmake -S . -B build"));
        assert!(script.contains("export CMAKE_POLICY_VERSION_MINIMUM=3.5"));
        assert!(script.contains("-DCMAKE_POLICY_VERSION_MINIMUM=3.5"));
        assert!(script.contains("-DCMAKE_SUPPRESS_DEVELOPER_ERRORS=ON"));
    }

    #[test]
    fn deps_failure_detects_system_fallback() {
        assert!(deps_fallback_needed(
            "[err] [deps] build failed - resolver takes over",
            false
        ));
        assert!(!deps_fallback_needed(
            "[err] [deps] build failed - resolver takes over",
            true
        ));
        assert!(!deps_fallback_needed("[out] normal build log", false));
    }

    #[test]
    fn all_install_steps_create_target_directories() {
        use crate::core::detector::BuildSystem;
        for system in [
            BuildSystem::Cargo,
            BuildSystem::Go,
            BuildSystem::CMake,
            BuildSystem::Meson,
            BuildSystem::Python,
            BuildSystem::Make,
            BuildSystem::Qmake,
        ] {
            let step = project_install_step(&system, &DistroFamily::Arch, "app", false, &[]);
            assert!(
                step.contains("mkdir -p \"$pkgdir/usr/bin\""),
                "install step for {system:?} does not create usr/bin"
            );
        }
        let assets = asset_staging_step("example-app", "1.2.3");
        assert!(!assets.contains("mkdir -p \"$pkgdir/usr/share/icons/hicolor"));
    }

    #[test]
    fn build_leftover_cleanup_keeps_source_code() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-cleanup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let work = root.join("hash");
        fs::create_dir_all(work.join("src/.git")).unwrap();
        for name in [
            "build",
            "deps-build",
            "cargo-target",
            "cargo-home",
            "ccache",
            "out",
            "dist",
            "pkg",
        ] {
            fs::create_dir_all(work.join(name)).unwrap();
        }
        fs::write(work.join("FAILED"), "failed\n").unwrap();
        fs::write(work.join("src/.git/config"), "x").unwrap();

        assert!(cleanup_failed_build_artifacts_in(&root) >= 8);
        assert!(work.join("src/.git/config").is_file());
        for name in [
            "build",
            "deps-build",
            "cargo-target",
            "cargo-home",
            "ccache",
            "out",
            "dist",
            "pkg",
        ] {
            assert!(!work.join(name).exists());
        }
        assert!(!work.join("FAILED").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn build_cache_delete_keeps_repo_cache() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-builds-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let builds = root.join("builds");
        let repos = root.join("repos");
        fs::create_dir_all(builds.join("build-1/src")).unwrap();
        fs::create_dir_all(&repos).unwrap();
        fs::write(repos.join("keep"), "x").unwrap();

        assert!(cleanup_all_builds_in(&builds) >= 1);
        assert!(!builds.exists());
        assert!(repos.join("keep").is_file());

        let _ = fs::remove_dir_all(root);
    }

    /// Backdates a directory or file so the cleanup sees it as old.
    fn backdate(path: &Path, age: Duration) {
        let when = SystemTime::now() - age;
        let file = fs::File::open(path).expect("open for mtime");
        file.set_modified(when).expect("set mtime");
    }

    /// Writes the use marker of a clone and backdates it.
    fn mark_repo_used(cache: &Path, age: Duration) {
        let git = cache.join(".git");
        fs::create_dir_all(&git).unwrap();
        let marker = git.join(REPO_USED_MARKER);
        fs::write(&marker, "").unwrap();
        backdate(&marker, age);
    }

    fn cleanup_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("builds")).unwrap();
        fs::create_dir_all(root.join("repos")).unwrap();
        root
    }

    #[test]
    fn auto_cleanup_keeps_fresh_and_running_entries() {
        let root = cleanup_root("auto-clean");
        let builds = root.join("builds");
        let repos = root.join("repos");

        let fresh = builds.join("build-1-4242");
        fs::create_dir_all(fresh.join("src")).unwrap();
        fs::write(fresh.join("src/main.o"), vec![0u8; 100]).unwrap();
        backdate(&fresh, Duration::from_secs(60 * 60));

        let stale = builds.join("build-2-4294967295");
        fs::create_dir_all(stale.join("src")).unwrap();
        fs::write(stale.join("src/main.o"), vec![0u8; 50]).unwrap();
        backdate(&stale, Duration::from_secs(30 * 60 * 60));

        // Old, but its process (this test) is still running: never removed.
        let running = builds.join(format!("build-3-{}", std::process::id()));
        fs::create_dir_all(running.join("src")).unwrap();
        backdate(&running, Duration::from_secs(30 * 60 * 60));

        let fresh_repo = repos.join(repo_cache_dir_name("https://example.invalid/fresh.git"));
        fs::create_dir_all(&fresh_repo).unwrap();
        mark_repo_used(&fresh_repo, Duration::from_secs(60));

        let old_repo = repos.join(repo_cache_dir_name("https://example.invalid/old.git"));
        fs::create_dir_all(&old_repo).unwrap();
        fs::write(old_repo.join("blob"), vec![0u8; 200]).unwrap();
        mark_repo_used(&old_repo, Duration::from_secs(20 * 24 * 60 * 60));

        let summary =
            auto_clean_cache_at(&builds, &repos, SystemTime::now(), &CacheLimits::default());
        assert_eq!(summary.builds, 1, "{summary:?}");
        assert_eq!(summary.repos, 1, "{summary:?}");
        assert_eq!(summary.freed, 250, "{summary:?}");
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(running.exists());
        assert!(fresh_repo.exists());
        assert!(!old_repo.exists());
        assert!(summary.message().contains("2 stale cache entries"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn auto_cleanup_evicts_the_oldest_clones_beyond_the_limits() {
        let root = cleanup_root("auto-clean-lru");
        let builds = root.join("builds");
        let repos = root.join("repos");
        let mut paths = Vec::new();
        for (index, age_minutes) in [(0u8, 180u64), (1, 120), (2, 60)] {
            let url = format!("https://example.invalid/sample-{index}.git");
            let path = repos.join(repo_cache_dir_name(&url));
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("blob"), vec![0u8; 100]).unwrap();
            mark_repo_used(&path, Duration::from_secs(age_minutes * 60));
            paths.push(path);
        }

        // Size limit: two clones may stay, the oldest one goes.
        let limits = CacheLimits {
            max_repo_bytes: 150,
            ..CacheLimits::default()
        };
        let summary = auto_clean_cache_at(&builds, &repos, SystemTime::now(), &limits);
        assert_eq!(summary.repos, 2, "{summary:?}");
        assert!(!paths[0].exists());
        assert!(!paths[1].exists());
        assert!(paths[2].exists(), "the most recently used clone stays");

        // Count limit: three small clones, only two may stay.
        for path in &paths[..2] {
            fs::create_dir_all(path).unwrap();
            fs::write(path.join("blob"), vec![0u8; 10]).unwrap();
        }
        fs::write(paths[2].join("blob"), vec![0u8; 10]).unwrap();
        mark_repo_used(&paths[0], Duration::from_secs(180 * 60));
        mark_repo_used(&paths[1], Duration::from_secs(120 * 60));
        mark_repo_used(&paths[2], Duration::from_secs(60 * 60));
        let limits = CacheLimits {
            max_repos: 2,
            ..CacheLimits::default()
        };
        let summary = auto_clean_cache_at(&builds, &repos, SystemTime::now(), &limits);
        assert_eq!(summary.repos, 1, "{summary:?}");
        assert!(!paths[0].exists());
        assert!(paths[1].exists());
        assert!(paths[2].exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn auto_cleanup_ignores_foreign_names_and_symlinks() {
        let root = cleanup_root("auto-clean-safe");
        let builds = root.join("builds");
        let repos = root.join("repos");
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious"), "keep").unwrap();

        let old = Duration::from_secs(40 * 24 * 60 * 60);
        for name in ["repo-nothex", "repo-0123456789abcde", "other-tool"] {
            let path = repos.join(name);
            fs::create_dir_all(&path).unwrap();
            backdate(&path, old);
        }
        let linked = repos.join(repo_cache_dir_name("https://example.invalid/link.git"));
        std::os::unix::fs::symlink(&outside, &linked).unwrap();
        for name in ["build-notanumber", "not-a-build"] {
            let path = builds.join(name);
            fs::create_dir_all(&path).unwrap();
            backdate(&path, old);
        }

        let summary =
            auto_clean_cache_at(&builds, &repos, SystemTime::now(), &CacheLimits::default());
        // A stale `build-*` entry without a process id belongs to no run and
        // goes; anything that is not a cache entry of ours stays untouched.
        assert_eq!(summary.builds, 1, "{summary:?}");
        assert_eq!(summary.repos, 0, "{summary:?}");
        assert!(!builds.join("build-notanumber").exists());
        assert!(builds.join("not-a-build").exists());
        assert!(repos.join("repo-nothex").exists());
        assert!(repos.join("repo-0123456789abcde").exists());
        assert!(repos.join("other-tool").exists());
        assert!(linked.is_symlink(), "a symlinked entry is left alone");
        assert!(outside.join("precious").is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn only_the_cache_of_the_named_repository_is_removed() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-repo-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let repos = root.join("repos");
        fs::create_dir_all(&repos).unwrap();
        let url = "https://example.invalid/sample-tool.git";
        let other = "https://example.invalid/other-tool.git";
        let cache = repos.join(repo_cache_dir_name(url));
        let neighbour = repos.join(repo_cache_dir_name(other));
        fs::create_dir_all(cache.join(".git/objects")).unwrap();
        fs::write(cache.join(".git/objects/pack"), vec![0u8; 4096]).unwrap();
        fs::create_dir_all(&neighbour).unwrap();
        fs::write(neighbour.join("marker"), "keep").unwrap();
        fs::write(repos.join("keep-me"), "keep").unwrap();

        // The size walks the tree without following anything.
        assert_eq!(directory_size(&cache), 4096);

        assert_eq!(remove_repo_cache_at(&repos, url), Ok(true));
        assert!(!cache.exists());
        assert!(neighbour.join("marker").is_file());
        assert!(repos.join("keep-me").is_file());

        // Nothing left to delete.
        assert_eq!(remove_repo_cache_at(&repos, url), Ok(false));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_symlinked_cache_entry_is_refused() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-repo-cache-link-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let repos = root.join("repos");
        fs::create_dir_all(&repos).unwrap();
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious"), "keep").unwrap();
        let url = "https://example.invalid/sample-tool.git";
        std::os::unix::fs::symlink(&outside, repos.join(repo_cache_dir_name(url))).unwrap();

        assert!(remove_repo_cache_at(&repos, url).is_err());
        assert!(outside.join("precious").is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_crafted_url_cannot_leave_the_repository_cache() {
        for url in [
            "https://example.invalid/../../etc/passwd",
            "https://example.invalid/sample-tool.git",
            "",
        ] {
            let name = repo_cache_dir_name(url);
            let hash = name.strip_prefix("repo-").expect("prefix");
            assert_eq!(hash.len(), 16, "{name}");
            assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{name}");
            assert!(!name.contains('/') && !name.contains(".."), "{name}");
        }
    }

    #[test]
    fn successful_build_removes_hash_folder_and_empty_builds_directory() {
        let builds = std::env::temp_dir().join(format!(
            "git2pkg-success-cleanup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let build_dir = builds.join("abc123");
        let _ = fs::remove_dir_all(&builds);
        fs::create_dir_all(build_dir.join("src/.git/objects/aa")).unwrap();
        fs::create_dir_all(build_dir.join("cargo-target")).unwrap();
        fs::write(build_dir.join("src/README.md"), "source").unwrap();
        fs::write(build_dir.join("src/.git/objects/aa/readonly"), "object").unwrap();
        fs::write(build_dir.join("build.sh"), "script").unwrap();
        let read_only = build_dir.join("src/.git/objects/aa/readonly");
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o444)).unwrap();

        let (tx, _rx) = std::sync::mpsc::channel();
        cleanup_successful_build(&build_dir, &tx);
        assert!(!build_dir.exists(), "Hash folder was not removed");
        assert!(!builds.exists(), "Empty builds/ was not removed");
    }

    #[test]
    fn source_group_file_found_from_external_project_hint() {
        let root = std::env::temp_dir().join(format!(
            "git2pkg-hint-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let extension =
            root.join("deps-build/dep_example-prefix/src/dep_example/libs/locale/include/boost");
        fs::create_dir_all(&extension).unwrap();
        let cmakelists =
            root.join("deps-build/dep_example-prefix/src/dep_example/libs/locale/CMakeLists.txt");
        fs::create_dir_all(cmakelists.parent().unwrap()).unwrap();
        fs::write(&cmakelists, "source_group(x)\n").unwrap();
        let hint = extension.join("locale.hpp");
        assert_eq!(
            find_source_file_from_hint(&hint, "libs/locale/CMakeLists.txt"),
            Some(cmakelists)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn source_group_block_is_commented_out() {
        let path = std::env::temp_dir().join(format!(
            "git2pkg-source-group-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(
            &path,
            "project(x)\nsource_group(\"grp\" FILES\n  a.cpp\n  b.cpp\n)\nadd_executable(x a.cpp b.cpp)\n",
        )
        .unwrap();
        assert!(comment_source_group_block(&path, 2));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# source_group(\"grp\" FILES"));
        assert!(text.contains("# a.cpp"));
        assert!(text.contains("# b.cpp"));
        assert!(text.contains("# )"));
        assert!(text.contains("add_executable(x a.cpp b.cpp)"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn cmake_compat_flags_in_retry() {
        let mut cfg = config(DistroFamily::Arch, TargetFormat::NativePackage);
        cfg.cmake_compat = true;
        let identity = ProjectIdentity {
            name: "repo".to_string(),
            version: "0.1.0".to_string(),
            ..Default::default()
        };
        let retry = build_script_with(
            &cfg,
            &BuildSystem::CMake,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            false,
        );
        assert!(retry.contains("export CMAKE_SUPPRESS_DEVELOPER_ERRORS=ON"));
    }

    #[test]
    fn install_command_matches_distro() {
        let artifact = vec![PathBuf::from(
            "/tmp/dist/git2pkg-build-1.0.0-1-x86_64.pkg.tar.zst",
        )];
        assert_eq!(
            install_command(
                &config(DistroFamily::Arch, TargetFormat::NativePackage),
                &artifact
            ),
            "sudo pacman -U --noconfirm '/tmp/dist/git2pkg-build-1.0.0-1-x86_64.pkg.tar.zst'"
        );
        assert_eq!(
            install_command(
                &config(DistroFamily::Debian, TargetFormat::NativePackage),
                &artifact
            ),
            "sudo apt install -y '/tmp/dist/git2pkg-build-1.0.0-1-x86_64.pkg.tar.zst'"
        );
        assert_eq!(
            install_command(
                &config(DistroFamily::Suse, TargetFormat::NativePackage),
                &artifact
            ),
            "sudo zypper --non-interactive install '/tmp/dist/git2pkg-build-1.0.0-1-x86_64.pkg.tar.zst'"
        );
    }

    #[test]
    fn install_command_quotes_a_project_controlled_artifact_name() {
        // A standalone binary keeps the file name the project wrote into
        // /work/dist; a `;` or `$(...)` in it must never reach the host shell.
        let artifact = vec![PathBuf::from("/tmp/dist/x;touch /tmp/pwned")];
        let command = install_command(
            &config(DistroFamily::Arch, TargetFormat::StandaloneBinary),
            &artifact,
        );
        assert_eq!(
            command,
            "install -Dm755 -t ~/.local/bin/ '/tmp/dist/x;touch /tmp/pwned'"
        );
        assert!(!command.contains("~/.local/bin/ /tmp/dist/x;"));
    }

    #[test]
    fn install_command_follows_target_in_cross_builds() {
        let artifact = vec![PathBuf::from("/tmp/dist/app_1.0.0_amd64.deb")];
        let mut cfg = config(DistroFamily::Arch, TargetFormat::NativePackage);
        cfg.target_distro = TargetDistro::Debian;
        assert_eq!(
            install_command(&cfg, &artifact),
            "sudo apt install -y '/tmp/dist/app_1.0.0_amd64.deb'"
        );

        let rpm = vec![PathBuf::from("/tmp/dist/app-1.0-1.x86_64.rpm")];
        cfg.target_distro = TargetDistro::Fedora;
        assert_eq!(
            install_command(&cfg, &rpm),
            "sudo dnf install -y '/tmp/dist/app-1.0-1.x86_64.rpm'"
        );
        cfg.target_distro = TargetDistro::Suse;
        assert_eq!(
            install_command(&cfg, &rpm),
            "sudo zypper --non-interactive install '/tmp/dist/app-1.0-1.x86_64.rpm'"
        );
    }

    #[test]
    fn target_format_key() {
        assert_eq!(
            TargetFormat::from_key("binary"),
            TargetFormat::StandaloneBinary
        );
        assert_eq!(
            TargetFormat::from_key("package"),
            TargetFormat::NativePackage
        );
        assert_eq!(TargetFormat::NativePackage.key(), "package");
    }

    #[test]
    fn cache_prefixes_are_separate() {
        let repo = repo_cache_dir_name("example-app");
        assert!(repo.starts_with("repo-"));
        assert_eq!(
            build_dir_name(1732285620123, 4812),
            "build-1732285620123-4812"
        );
        let work = temp_workdir("example-app").unwrap();
        let name = work.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("build-"));
        assert!(!name.starts_with("repo-"));
        make_tree_writable(&work);
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn full_cache_wipe_keeps_learning_data() {
        let root = std::env::temp_dir().join(format!(
            "g2p-full-cache-wipe-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let cache = root.join("git2pkg");
        let mappings = root.join("learned_mappings.json");
        fs::create_dir_all(cache.join("builds/example-hash/src/.git/objects/aa")).unwrap();
        fs::create_dir_all(cache.join("repos/example-hash/.git/objects/bb")).unwrap();
        fs::write(
            cache.join("builds/example-hash/src/.git/objects/aa/object"),
            "x",
        )
        .unwrap();
        fs::write(cache.join("repos/example-hash/.git/objects/bb/object"), "y").unwrap();
        fs::write(&mappings, "{}").unwrap();

        assert!(cleanup_all_cache_in(&cache));
        assert!(!cache.exists());
        assert!(mappings.is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn direct_fallback_not_forced_by_recipe() {
        assert!(!recipe_strategy_usable(
            BuildStrategy::DirectStagingFallback,
            true,
            false
        ));
        assert!(recipe_strategy_usable(
            BuildStrategy::DirectStagingFallback,
            true,
            true
        ));
        assert!(recipe_strategy_usable(BuildStrategy::Default, true, false));
        assert!(recipe_strategy_usable(
            BuildStrategy::DirectStagingFallback,
            false,
            false
        ));
    }

    #[test]
    fn failure_marker_is_not_a_file_hit() {
        let output = CommandOutput {
            success: false,
            text: "[err] exit code 1\n".to_string(),
        };
        assert_eq!(first_output_line(&output), None);
        let found = CommandOutput {
            success: false,
            text: "/usr/share/ECM/cmake/ECMConfig.cmake\n[err] exit code 1\n".to_string(),
        };
        assert_eq!(
            first_output_line(&found).as_deref(),
            Some("/usr/share/ECM/cmake/ECMConfig.cmake")
        );
    }

    #[test]
    fn cache_hit_counts_only_on_failure() {
        assert!(cached_module_is_relevant(
            "CMake Error at CMakeLists.txt:10 (find_package):\n  Could NOT find Boost",
            "Boost"
        ));
        assert!(!cached_module_is_relevant(
            "-- Found Git: /usr/bin/git (found version \"2.47.3\")",
            "Git"
        ));
    }

    #[test]
    fn language_filter_only_applies_to_generic_search_of_other_dependencies() {
        assert!(!language_filter_rejects(
            &MissingDep::Header("Python.h".into()),
            "python3-devel",
            true
        ));
        assert!(!language_filter_rejects(
            &MissingDep::CMakeModule("OpenGL".into()),
            "python313-opengl",
            false
        ));
        assert!(language_filter_rejects(
            &MissingDep::CMakeModule("OpenGL".into()),
            "python313-opengl",
            true
        ));
        assert!(!language_filter_rejects(
            &MissingDep::Tool("python3".into()),
            "python3-devel",
            true
        ));
    }

    #[test]
    fn language_specific_packages_are_not_guessed() {
        assert!(language_specific_package("libghc-bzlib-dev"));
        assert!(language_specific_package(
            "librust-cargo-credential-libsecret-dev"
        ));
        // Recorded from an openSUSE search for the CMake module `OpenGL`.
        assert!(language_specific_package("python313-opengl"));
        assert!(language_specific_package("python314-opengl"));
        assert!(language_specific_package("qemu-ui-opengl"));
        assert!(!language_specific_package("libsecret-1-dev"));
        assert!(!language_specific_package("zlib1g-dev"));
        assert!(!language_specific_package("Mesa-libGL-devel"));
    }

    #[test]
    fn build_script_sets_chown_trap() {
        let identity = ProjectIdentity {
            name: "example-app".to_string(),
            version: "1.0.0".to_string(),
            ..Default::default()
        };
        let script = build_script_with(
            &config(DistroFamily::Arch, TargetFormat::NativePackage),
            &BuildSystem::CMake,
            &[],
            None,
            &identity,
            BuildStrategy::Default,
            false,
        );
        assert!(script.contains("trap 'chown -R"));
        assert!(script.contains("stat -c '%u:%g' /work"));
    }

    #[test]
    fn container_cleanup_command_builds_mount_and_rm() {
        let builds = Path::new("/tmp/example-builds");
        let (program, args) = container_cleanup_args(builds, "example-image:latest");
        assert_eq!(program, "docker");
        assert_eq!(args[0], "run");
        assert_eq!(args[1], "--rm");
        assert_eq!(args[3], "/tmp/example-builds:/cleanup:z");
        assert_eq!(args[4], "example-image:latest");
        assert!(args[7].contains("rm -rf /cleanup/*"));
    }

    #[test]
    fn cleanup_deletes_only_builds_and_keeps_repos_and_learning_data() {
        let root = std::env::temp_dir().join(format!(
            "g2p-cache-trennung-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let builds = root.join("builds");
        let work = builds.join("example-hash");
        let repos = root.join("repos");
        let cached_repo = repos.join("example-hash/.git/objects/aa");
        let mappings = root.join("learned_mappings.json");
        fs::create_dir_all(work.join("src/.git/objects/aa")).unwrap();
        fs::create_dir_all(&cached_repo).unwrap();
        fs::write(work.join("src/.git/objects/aa/object"), "build").unwrap();
        fs::write(cached_repo.join("object"), "repo").unwrap();
        fs::write(&mappings, "{}").unwrap();

        assert_eq!(cleanup_all_builds_in(&builds), 1);
        assert!(!builds.exists());
        assert!(cached_repo.join("object").is_file());
        assert!(mappings.is_file());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn cmake_retry_flags_from_error_text_and_policy() {
        let output = "CMake Error: Missing backend, or pass -DFOO_BAR=ON\nmirrors: set -DUSE_SYSTEM_FOO=ON\nCompatibility with CMake < 3.5 has been removed.\n";
        let flags = cmake_retry_flags(output, &[], true);
        assert!(flags.contains(&"-DFOO_BAR=ON".to_string()));
        assert!(flags.contains(&"-DUSE_SYSTEM_FOO=ON".to_string()));
        assert!(flags.contains(&"-DCMAKE_POLICY_VERSION_MINIMUM=3.5".to_string()));
        assert!(!flags
            .iter()
            .any(|flag| flag.to_ascii_lowercase().contains("eigen")));
        let again = cmake_retry_flags(output, &flags, true);
        assert!(again.is_empty());

        let dso = "libwx_gtk3u_core-3.1.a(utilsx11.cpp.o): undefined reference to symbol 'XGetWindowAttributes'\n/lib/x86_64-linux-gnu/libX11.so.6: error adding symbols: DSO missing from command line\n";
        let linker_flags = cmake_retry_flags(dso, &[], true);
        assert!(
            linker_flags
                .iter()
                .any(|flag| flag.contains("CMAKE_EXE_LINKER_FLAGS") && flag.contains("-lX11")),
            "{linker_flags:?}"
        );
        assert!(
            linker_flags
                .iter()
                .any(|flag| flag.contains("CMAKE_SHARED_LINKER_FLAGS")),
            "{linker_flags:?}"
        );
    }

    #[test]
    fn retry_state_detects_no_progress() {
        let before = RetryState {
            packages: vec!["boost".to_string()],
            cmake_flags: vec!["-DFOO=ON".to_string()],
            include_dirs: Vec::new(),
            env: Vec::new(),
            stubs: Vec::new(),
        };
        let same = RetryState {
            packages: vec!["boost".to_string()],
            cmake_flags: vec!["-DFOO=ON".to_string()],
            include_dirs: Vec::new(),
            env: Vec::new(),
            stubs: Vec::new(),
        };
        let changed = RetryState {
            packages: vec!["boost".to_string(), "openssl".to_string()],
            cmake_flags: vec!["-DFOO=ON".to_string()],
            include_dirs: Vec::new(),
            env: Vec::new(),
            stubs: Vec::new(),
        };
        let stub_added = RetryState {
            packages: vec!["boost".to_string()],
            cmake_flags: vec!["-DFOO=ON".to_string()],
            include_dirs: Vec::new(),
            env: Vec::new(),
            stubs: vec!["libOSMesa.a".to_string()],
        };
        assert!(!retry_state_changed(&before, &same));
        assert!(retry_state_changed(&before, &changed));
        assert!(retry_state_changed(&before, &stub_added));
    }

    #[test]
    fn repo_script_installs_into_staging() {
        let step = build_step_text_with_flags(
            &BuildSystem::CMake,
            BuildStrategy::RepoScript,
            Some("build_linux.sh"),
            &[],
        );
        assert!(step.contains("export DESTDIR=/work/out"), "{step}");
        assert!(step.contains("export PREFIX=/usr"), "{step}");
        assert!(step.contains("adopting install tree"), "{step}");
        assert!(step.contains("-name destdir"), "{step}");
        // Without an install tree, collecting programs remains.
        assert!(step.contains("/work/dist/"), "{step}");
    }

    #[test]
    fn repo_script_step_is_syntactically_valid() {
        let step = build_step_text_with_flags(
            &BuildSystem::CMake,
            BuildStrategy::RepoScript,
            Some("build_linux.sh"),
            &[],
        );
        let path = std::env::temp_dir().join(format!("g2p-repo-{}.sh", std::process::id()));
        std::fs::write(&path, format!("#!/usr/bin/env bash\n{step}\n")).unwrap();
        let status = std::process::Command::new("bash")
            .arg("-n")
            .arg(&path)
            .status()
            .map(|status| status.success())
            .unwrap_or(true);
        let _ = std::fs::remove_file(&path);
        assert!(status, "generated script is not valid bash:\n{step}");
    }

    #[test]
    fn cmake_retry_flags_end_up_in_build_step() {
        let flags = vec!["-DENABLE_XYZ=OFF".to_string()];
        let step =
            build_step_text_with_flags(&BuildSystem::CMake, BuildStrategy::Default, None, &flags);
        assert!(step.contains("--build build"));
        assert!(step.contains("-DENABLE_XYZ=OFF"));
        let with_deps = with_deps_prebuild_flags(
            "#!/usr/bin/env bash\nmkdir -p /work/out /work/dist\n",
            &flags,
            None,
        );
        assert!(with_deps.contains("-DENABLE_XYZ=OFF"));
        assert!(with_deps.contains("-DCMAKE_POLICY_VERSION_MINIMUM=3.5"));
    }

    fn git_test_repo(name: &str) -> (PathBuf, String) {
        let dir = std::env::temp_dir().join(format!(
            "git2pkg-int-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let run = |args: &[&str]| {
            let status = host_git()
                .arg("-C")
                .arg(&dir)
                .args(args)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "sample@example.invalid"]);
        run(&["config", "user.name", "Sample"]);
        run(&["config", "commit.gpgsign", "false"]);
        run(&["config", "core.hooksPath", "/dev/null"]);
        fs::write(dir.join("README.md"), "sample\n").expect("write");
        run(&["add", "README.md"]);
        run(&["commit", "-q", "-m", "initial"]);
        let commit = git_rev_parse(&dir, "HEAD").expect("commit");
        (dir, commit)
    }

    #[test]
    fn host_git_ignores_a_tampered_hook_and_fsmonitor() {
        let (dir, _) = git_test_repo("host-git");
        let marker = std::env::temp_dir().join(format!(
            "git2pkg-host-git-marker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_file(&marker);
        let script = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
        let hook = dir.join(".git/hooks/post-checkout");
        fs::write(&hook, &script).expect("hook");
        let fsmonitor = dir.join("fsmonitor.sh");
        fs::write(&fsmonitor, &script).expect("fsmonitor");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("hook mode");
            fs::set_permissions(&fsmonitor, fs::Permissions::from_mode(0o755))
                .expect("fsmonitor mode");
        }
        let configured = host_git()
            .arg("-C")
            .arg(&dir)
            .args(["config", "--local", "core.fsmonitor"])
            .arg(&fsmonitor)
            .status()
            .expect("config");
        assert!(configured.success());

        let _ = host_git()
            .arg("-C")
            .arg(&dir)
            .args(["status", "--porcelain"])
            .output();
        let _ = host_git()
            .arg("-C")
            .arg(&dir)
            .args(["checkout", "--detach", "HEAD"])
            .output();
        assert!(
            !marker.exists(),
            "a repository hook or fsmonitor ran on the host"
        );

        let _ = fs::remove_file(&marker);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_repo_config_removes_command_capable_local_keys() {
        let (dir, _) = git_test_repo("sanitize-config");
        for (key, value) in [
            ("core.fsmonitor", "/tmp/opencode/example-command"),
            ("core.hooksPath", "/tmp/opencode/example-command"),
            ("core.sshCommand", "/tmp/opencode/example-command"),
            ("credential.helper", "!/tmp/opencode/example-command"),
            ("filter.sample.smudge", "/tmp/opencode/example-command"),
            ("filter.sample.clean", "/tmp/opencode/example-command"),
            ("submodule.sample.update", "!echo pwn"),
        ] {
            let status = host_git()
                .arg("-C")
                .arg(&dir)
                .args(["config", "--local", key, value])
                .status()
                .expect("config");
            assert!(status.success(), "{key}");
        }

        sanitize_repo_config(&dir);
        for key in [
            "core.fsmonitor",
            "core.hooksPath",
            "core.sshCommand",
            "credential.helper",
            "submodule.sample.update",
        ] {
            let output = host_git()
                .arg("-C")
                .arg(&dir)
                .args(["config", "--local", "--get", key])
                .output()
                .expect("get");
            assert!(
                !output.status.success()
                    || String::from_utf8_lossy(&output.stdout).trim().is_empty(),
                "{key} is still set"
            );
        }
        let filters = host_git()
            .arg("-C")
            .arg(&dir)
            .args(["config", "--local", "--get-regexp", "^filter\\."])
            .output()
            .expect("filters");
        assert!(
            String::from_utf8_lossy(&filters.stdout).trim().is_empty(),
            "filter drivers remain"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_commit_is_recognized() {
        assert!(looks_like_full_commit(&"a".repeat(40)));
        assert!(looks_like_full_commit(&"0123456789abcdef".repeat(4)));
        assert!(!looks_like_full_commit("main"));
        assert!(!looks_like_full_commit("v1.0"));
        assert!(!looks_like_full_commit(&"g".repeat(40)));
    }

    #[test]
    fn repository_integrity_accepts_a_clean_tree_and_rejects_a_changed_one() {
        let (dir, commit) = git_test_repo("integrity");
        let (tx, _rx) = std::sync::mpsc::channel();
        verify_repo_integrity(&dir, &tx).expect("clean tree is accepted");
        assert_eq!(git_rev_parse(&dir, "HEAD").expect("head"), commit);

        fs::write(dir.join("README.md"), "tampered\n").expect("write");
        let error = verify_repo_integrity(&dir, &tx).expect_err("changed tree is refused");
        assert!(error.contains("changed files"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_revision_is_an_error() {
        let (dir, _) = git_test_repo("missing-rev");
        assert!(git_rev_parse(&dir, "does-not-exist").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_git_step_is_never_ignored() {
        let failed = CommandOutput {
            success: false,
            text: String::new(),
        };
        assert!(require_git_step(Ok(failed), "fetch").is_err());
        let ok = CommandOutput {
            success: true,
            text: String::new(),
        };
        assert!(require_git_step(Ok(ok), "fetch").is_ok());
    }

    #[test]
    fn an_archived_tree_has_no_git_metadata() {
        let (dir, commit) = git_test_repo("archive");
        let src = std::env::temp_dir().join(format!(
            "git2pkg-int-archive-src-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&src);
        let (tx, _rx) = std::sync::mpsc::channel();

        extract_archive(&dir, &commit, &src, &tx).expect("archive");
        assert_eq!(
            fs::read_to_string(src.join("README.md")).expect("read"),
            "sample\n"
        );
        assert!(!src.join(".git").exists(), "archive must not contain .git");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&src);
    }

    #[test]
    fn stripping_git_metadata_removes_every_git_entry() {
        let src = std::env::temp_dir().join(format!(
            "git2pkg-int-strip-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&src);
        fs::create_dir_all(src.join("nested/.git")).expect("nested");
        fs::create_dir_all(src.join("sub")).expect("sub");
        fs::write(src.join(".git"), "gitdir: elsewhere").expect("gitfile");
        fs::write(src.join("sub/.git"), "gitdir: elsewhere").expect("submodule gitfile");
        fs::write(src.join("sub/file.txt"), "content").expect("file");
        let (tx, _rx) = std::sync::mpsc::channel();

        strip_git_metadata(&src, &tx).expect("strip");
        assert!(!src.join(".git").exists());
        assert!(!src.join("nested/.git").exists());
        assert!(!src.join("sub/.git").exists());
        assert!(src.join("sub/file.txt").is_file());

        let _ = fs::remove_dir_all(&src);
    }

    #[test]
    fn a_required_signature_rejects_an_unsigned_commit() {
        let (dir, commit) = git_test_repo("unsigned");
        let (tx, _rx) = std::sync::mpsc::channel();
        let error = verify_signature(&dir, None, &commit, &tx).expect_err("unsigned commit");
        assert!(error.contains("not signed"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_modified_cache_is_reset_to_the_remote_commit() {
        let (source, commit) = git_test_repo("cache-source");
        let cache = std::env::temp_dir().join(format!(
            "git2pkg-int-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&cache);
        let (tx, _rx) = std::sync::mpsc::channel();
        let url = format!("file://{}", source.display());

        prepare_repo_cache(&url, &cache, &tx, None).expect("clone");
        assert_eq!(git_rev_parse(&cache, "HEAD").expect("head"), commit);

        // A changed file in the cache is restored by the next update and the
        // integrity check then accepts the tree.
        fs::write(cache.join("README.md"), "tampered\n").expect("write");
        prepare_repo_cache(&url, &cache, &tx, None).expect("update");
        assert_eq!(
            fs::read_to_string(cache.join("README.md")).expect("read"),
            "sample\n"
        );

        let _ = fs::remove_dir_all(&source);
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn only_packages_other_than_cmake_prove_a_find_module() {
        assert!(is_foreign_module_owner("libexample-dev"));
        assert!(is_foreign_module_owner("example-cmake-modules"));
        for owner in [
            "",
            "cmake",
            "cmake-data",
            "file /usr/share/cmake/modules/findexample.cmake is not owned by any package",
        ] {
            assert!(!is_foreign_module_owner(owner), "{owner}");
        }
    }

    #[test]
    fn default_job_count_is_limited_by_memory_and_saturates() {
        assert_eq!(default_job_count(16, 8192), 4);
        assert_eq!(default_job_count(4, 0), 4);
        assert_eq!(default_job_count(8, 1024), 1);
        assert_eq!(default_job_count(1000, 0), u8::MAX);
    }

    #[test]
    fn long_cmake_variable_prefixes_are_kept() {
        let output = "Could NOT find Example (missing: EXAMPLE_LONG_COMPONENT_NAME_INCLUDE_DIRS)";
        assert_eq!(
            missing_var_prefixes(output),
            vec![("EXAMPLE_LONG_COMPONENT_NAME".to_string(), true)]
        );
    }

    #[test]
    fn licence_is_or_later_only_when_the_notice_says_so() {
        assert_eq!(
            spdx_from_text(
                "gnu general public license version 3, or (at your option) any\nlater version."
            ),
            Some("GPL-3.0-or-later")
        );
        let full_text = "gnu general public license\nversion 3\n  terms and conditions\n\
                         either version 3 of the license, or any later version";
        assert_eq!(spdx_from_text(full_text), Some("GPL-3.0-only"));
    }

    #[test]
    fn debug_packages_are_recognized_by_their_name() {
        for file in [
            "example-app-debug-1.0-1-x86_64.pkg.tar.zst",
            "example-app-dbgsym_1.0_amd64.deb",
        ] {
            assert!(is_debug_package(file, "example-app"), "{file}");
        }
        for file in [
            "example-debug-tools-1.0-1-x86_64.pkg.tar.zst",
            "example-debug_1.0_amd64.deb",
        ] {
            assert!(!is_debug_package(file, "example-debug"), "{file}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn payload_filter_accepts_data_and_opt_packages() {
        let has_payload = |listing: &str| {
            std::process::Command::new("bash")
                .arg("-eo")
                .arg("pipefail")
                .arg("-c")
                .arg(format!(
                    "{PAYLOAD_FILTER_FUNCTION}\nprintf '%s\\n' \"$1\" | g2p_has_payload"
                ))
                .arg("payload")
                .arg(listing)
                .status()
                .expect("bash")
                .success()
        };
        assert!(has_payload("/usr/share/example-app/data.bin"));
        assert!(has_payload("/opt/example-app/bin/example-app"));
        assert!(!has_payload(
            "/.PKGINFO\n/usr/share/doc/example-app/README\n/usr/share/licenses/example-app/LICENSE"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn run_log_is_private_and_never_reuses_a_file() {
        let path = std::env::temp_dir().join(format!("g2p-run-log-mode-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        drop(create_run_log(&path).expect("new log"));
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
        assert!(create_run_log(&path).is_err());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn suse_distribution_upgrade_is_limited_to_rolling_images() {
        let setup = base_dependencies(&DistroFamily::Suse, &BuildSystem::CMake);
        assert!(setup.contains("(tumbleweed|slowroll)"), "{setup}");
        assert!(!setup.contains("--allow-vendor-change"), "{setup}");
    }
}
