# AGENTS.md — Working Rules for AI Coding Agents

This file is the authoritative, durable instruction set for any AI coding agent
working on `git2pkg`. Read it before changing anything. Keep it accurate when
the repository structure or the workflow changes.

> **Think first, then answer.** Every reply must be grounded in the repository,
> a file or an observed command output. If a statement cannot be verified, mark
> it as unverified instead of guessing. Details: rule 7 in section 4.

> User-facing documentation is maintained in five languages: the READMEs,
> `docs/how-it-works.*.md` and `SECURITY.*.md`. Rule 4 is authoritative. This
> agent guide is intentionally written in English.

> **Repository.** `git2pkg` is maintained at
> [`hyalcin70/git2pkg`](https://github.com/hyalcin70/git2pkg); `origin` is the
> canonical remote. Authorization for pushes, tags and releases: section 5.

---

## 1. Project Overview & Architecture

### Application & Supported Inputs

- `git2pkg` is a local Rust application with an `egui`/`eframe` desktop GUI
  and a headless CLI. Determinism is rule 1 in section 4.
- It builds public Git repositories inside ephemeral `docker` or `podman`
  containers and produces native Linux packages (`.pkg.tar.zst`, `.deb`,
  `.rpm`) or a standalone binary. The host system needs no compiler toolchain
  and no build libraries.
- Supported input projects are native Linux desktop and CLI applications using
  C/C++, Rust, Go, Python CLI tools, Meson, CMake, Cargo, Make, qmake or
  Autotools.
- Build decisions are rule-based: file detection, regular expressions over
  compiler output, and the package manager inside the container.

### Code Layout & Orchestration

- The container build orchestration, retry strategies, cache handling and
  cleanup live in `src/core/container.rs`. Packaging backends are modular under
  `src/core/packaging/`. The GUI lives in `src/gui/app.rs`.
- GUI strategy retries reuse the existing build workspace
  (`BuildConfig::workspace`) instead of cloning again and auto-save the previous
  failed log before clearing the live log.

### Dependency Resolution & Learning Store

- Dependency resolution is self-learning. It lives in
  `src/core/resolver.rs` (NOT `src/resolver.rs`). Learned mappings, repository
  profiles and build recipes are persisted under
  `~/.config/git2pkg/learned_mappings.json`.
- The learning store is safe against concurrent writers (GUI + CLI): every save
  merges the on-disk state under a short-lived lock file and replaces the file
  atomically. When the two sides disagree, the newer writer wins (a dependency
  by `last_seen`, a recipe by its touch stamp), so a stale process cannot
  resurrect a mapping another process just penalized or a superseded recipe.
  A file that exists but cannot be parsed is copied next to itself
  (`learned_mappings.json.corrupt`, a second one `.corrupt.1`), reported on
  stderr and left untouched - that run writes no learnings instead of replacing
  them with an empty store. The same damaged file is backed up only once, and no
  `.tmp`/`.corrupt` path follows a pre-created symlink. Every section is
  re-validated on load with the validators the importer uses, so a hand-edited or
  planted file cannot carry shell syntax (a healing command, a CMake flag, a
  Cargo feature string) into the generated build scripts. The store never falls
  back to `/tmp` when `HOME` is unset or empty; it then stays in memory for that
  run. All sections are bounded by deterministic LRU eviction
  (`MAX_LEARNED_PACKAGES`, `MAX_DEP_ENTRIES`, `MAX_NEGATIVE_ENTRIES`,
  `MAX_BUILD_FIXES`, `MAX_REPO_PROFILES`, `MAX_BUILD_RECIPES` in `resolver.rs`).
- The learning state is reset by `--reset-learning` or the GUI
  "Tools" menu → "Reset…". The GUI asks first, keeps the repository cache, and
  reports a failed removal.
  Schema migration does not require a manual reset.
- Learned rules can be shared: `--export-learning` writes the package table,
  verified healing rules and structure blocks under a schema and version,
  without repository hashes, URLs or paths. `--import-learning` and the GUI
  "Tools" menu merge such a file, validate every entry and reject shell syntax, URLs
  and unknown commands. A pre-configure command may only be an autotools
  bootstrap tool (`autoreconf`, `autoconf`, `aclocal`, `automake`,
  `libtoolize`), never `cmake -E`, `make` or `ninja`. A rule must be marked
  verified by the sender; an import never promotes an unverified rule. The
  import reports imported, already present and rejected entries.
- Declarative healing: repair rules are data, not Rust code. The built-in
  hypotheses live in `assets/healing_rules.json`; a run that fails on an unknown
  compiler/linker/configure/CMake error tries them one by one in the throwaway
  container (dropping the old objects when flags change). When a hypothesis
  carries the build past its error, the first `error:` line is abstracted - file
  paths, numbers and quoted names become regex placeholders - and stored as a
  verified rule in `learned_mappings.json`. The next project applies it on the
  first failure, and old files without the section still load. A rule filters on
  the canonical `BuildSystem::key()` (`autotools`, `make`, ...), never on the
  display `label()`; when the round budget is spent and no package can help, the
  unknown-error abort still offers every untried hypothesis exactly once.
- Structure learning: `learned_mappings.json` also keeps verified healing
  blocks per technical signature (`family|build system|traits|pkg-config
  modules`, for example `arch|cmake|deps_dir+submodules|gtk+-3.0`). A block holds
  the packages a project with that structure verified and `error pattern -> flag`
  fixes (`-D...` or `CFLAGS=...`). Packages are stored under the signature
  **plus the exact track composition**
  (`...|tracks:python+web-frontend:pnpm`); at lookup the engine merges only
  blocks whose track composition is a subset of the current project, most
  specific first. A Python-only project therefore never receives `npm`, `pnpm`
  or `nodejs` from a Python + frontend run. Build recipes use the same rule:
  generic keys always carry the exact composition, and a recipe is never
  written under the plain primary key, so a richer project cannot overwrite or
  leak packages into a leaner one. Flags stay on the track-independent
  signature and are applied only when the pattern (or the fix key) matches the
  current output; only a verified build teaches. Old files load unchanged - the
  section is additive with serde defaults.
- Dependency learnings are stored per kind and distro family
  (`family|kind|name`) with `package`, `verified`, `evidence`, `score` and
  `last_seen`. A package is learned only after it really provides the missing
  artifact (header, pkg-config module, CMake module, tool, linker library),
  verified inside the container - CMake modules via a minimal `find_package`
  probe, so built-in modules such as `ZLIB` are covered without a config file.
  Mappings that fail verification are scored down and blocked after two strikes;
  a mapping whose package is still missing in the next round is scored down as
  well ("install success is not a fix"). Package names that cannot be installed
  are cached per distro family too, never globally. Defaults and legacy flat
  mappings remain as fallbacks. `git2pkg --explain-learning` prints the learned
  table.
- Generic search candidates are ranked (exact name, prefix, suffix) and limited
  to five attempts per dependency. A container that stops answering during
  verification does not penalize the mapping; only a real missing artifact does.
- CMake dependency analysis is context-aware. `find_package`, header and library
  errors inside a CMake error block become CMakeModule/Header/Library entries,
  while `find_program`, explicit `command not found` and shell failures stay
  tools. `zypper search` output is parsed package-first: status lines
  (`Loading repository data...`, `Reading installed packages...`), table headers
  (`S | Name | Summary | Type`) and `... not in the repository` probes never
  become package names. A broken or empty version probe (`FinderBroken`) never
  penalizes a verified mapping: it switches to CMake config mode and sets
  `<Module>_DIR` when an installed config is found, without guessing package
  names. The CMake finder and prefix rules are in the subsection below. An
  install counts as successful when the package is in the package database
  afterwards, even if a post-transaction hook returned a non-zero exit code.
- **Generic include fallback:** when a compiler reports a missing header, the
  dependency resolution looks for the header below `/usr/include` /
  `/usr/local/include` and adds that directory via `BuildConfig::include_dirs`
  (exported as `CFLAGS`/`CXXFLAGS`). For pkg-config dependencies the `cflags`
  from `pkg-config` are added the same way. This is intentionally generic: never
  add project-specific include paths or macro definitions by name.
- Dependency patterns stay generic: an Autotools configure that aborts with
  `No curses lib was found` installs the curses development package; a Meson
  `Program <path> found: NO` (quoted, unquoted or a broken tool variable)
  installs the owner of the missing tool; a required Meson dependency that the
  configure aborts on (`You need to have <name> installed`) installs that
  pkg-config module, while optional `found: NO` lines are ignored; a missing
  `.gir` include reported by `g-ir-scanner` is a file dependency whose owner
  the package database names. The artifact search used for verification and
  for the owner query covers `share/gir-1.0` as well as include directories.
- A failed build overrides a dependency probe that wrongly reported the
  package as found; a probe is not proof when the build still fails. A missing
  "tool" for which no program appears but a pkg-config module of the same name
  exists counts as resolved (`json-c` provided by `libjson-c-dev`).
- A linker error is never turned into a package guess. `DSO missing from
  command line` names the missing library, which is added for the retry as
  `-Wl,--no-as-needed -l<name>` in `CMAKE_EXE_LINKER_FLAGS` and
  `CMAKE_SHARED_LINKER_FLAGS`. CMake `*_DIR-NOTFOUND` handling and superbuild
  config order are part of the CMake finder and prefix invariants above. The
  generic package search
  ignores `golang-`, `librust-`, `libghc-`, `elpa-`, `r-bioc-` and `node-`
  packages for C/C++ dependencies; the curated mapping table carries the common
  module names (`Freetype`, `Git`, `GTK3`, `LIBSECRET`, ...). Every curated
  module names all four supported families (arch, debian, fedora, suse) - a test
  enforces this, so no target silently falls back to a guessed package name.
- **Python runtime dependencies:** `[project].dependencies` in `pyproject.toml`
  is mapped to distribution packages through `assets/python_packages.json`
  (family overrides) and a naming convention (`python-<name>` on Arch,
  `python3-<name>` on Debian/Fedora/SUSE). A requirement that already carries a
  distribution prefix (`python-dateutil`) loses it first, so no
  `python-python-*`/`python3-python-*` name is ever built. Names listed as
  optional/heavy become weak dependencies (Arch optdepends, Debian/RPM
  Recommends). A distribution with no package for the family is logged and
  skipped. A distribution listed under
  `vendor` in the table is instead installed from PyPI **into the package** with
  `pip install --no-deps`; native companions listed under `native` become hard
  dependencies (for example `sounddevice` -> `portaudio` on Arch). This is the
  only PyPI access: the resolved version is whatever the requirement allows at
  build time, so such packages are not byte-reproducible. Nothing here is
  project-specific - the lists are generic library metadata. Native companions
  that no Python metadata names (for example ffmpeg or a CLI tool) are not
  inferred. On Debian/Ubuntu, `pip --prefix=/usr` installs
  under `usr/local`; the Python install step relocates the package tree to
  `/usr/lib/python3/dist-packages` and scripts to `/usr/bin`. RPM file lists
  quote every path (asset names contain spaces), drop pip's `RECORD`, and disable
  Fedora's automatic bytecode brp, whose `opt-1` files are created after the list
  and would otherwise make `rpmbuild` fail. The wheel is built once into
  `/work/dist` and the install step installs exactly that file
  (`--no-index --find-links=/work/dist`); a source install only remains as the
  fallback when no wheel exists. A top-level `conftest.py` that a wheel puts
  into `site-packages`/`dist-packages` (and its `__pycache__` bytecode) is
  removed from the staging tree, because a second package would collide with
  it; a `conftest.py` inside a package stays. A repository that ships a web
  frontend in `src-ui/` or `frontend/` (`package.json`) builds it before the
  wheel, so compiled assets end up in the package. The package manager comes
  from `pnpm-lock.yaml`/`yarn.lock` or the `packageManager` field (`pnpm`,
  `yarn`, otherwise `npm`); a missing `pnpm`/`yarn` is provided through
  `corepack enable` or `npm install -g` before the install runs. `nodejs` and
  `npm` are installed only when such a directory exists, and that check also
  runs with a prebuilt builder image (the images ship no Node.js). The npm step
  exports `HOME=/tmp` (writable cache as root) and ends with `|| exit 1`, so a
  failed frontend build never yields a package without its assets. If Corepack
  provides a pnpm that the container's Node.js cannot load (for example pnpm 11
  on Node 20), the step retries once with a compatible pnpm major (10, then 9)
  installed through npm before it fails. If the frontend tool itself demands a
  newer Node.js (`requires a minimum Node.js version of v...`), that Node
  release is downloaded from nodejs.org into `/work/node`, `node_modules` is
  rebuilt and the frontend step is retried once. A
  `build:prod`/`build:production` script or an Angular workspace
  (`angular.json`) selects the production build, because a dev build is
  unminified and may embed localhost URLs. Build flags follow the package
  manager: npm needs `--` between the script and its flags, pnpm and yarn pass
  them through directly, so no manager ever receives a stray `--`. Source maps
  (`*.js.map`, `*.css.map`) are deleted after staging - they only bloat the
  package. The build output is the directory of the first `index.html` (or
  JS/CSS bundle) up to four levels below `<ui>/dist` or `<ui>/build`, so nested
  `dist/<app>/browser/` layouts work; a single subdirectory and `dist`/`build`
  itself are the fallbacks. When the frontend directory has neither, the whole
  source tree is searched for files the build just wrote (ignoring
  `node_modules`, `.git` and the frontend sources); the directory that holds
  the entry page is staged. That covers tooling which writes straight into the
  backend package's `static/` directory. A parent directory named like a locale
  (`en-US`, `de-DE`) is kept: the step stages its parent, so the package keeps
  `static/frontend/<locale>/...` for localized single-page apps. The chosen
  directory is logged and staged in `/work/frontend`; the install step copies
  it into `<python-package>/static/frontend/` when the wheel ships a `static/`
  directory, otherwise into `usr/share/<package>/frontend/`. Overrides:
  `G2P_FRONTEND_DIR` (staging path, tests use it). A Django-style app
  (`templates/`, `apps.py`, `urls.py` or `views.py`, no `static/`) gets
  `<app>/static/frontend/` created as well. When no `templates/index.html`
  exists yet - the directory is created when missing - the primary entry page is
  copied there and, only for a Django project, an existing `<base href="...">` is pointed at
  `/static/frontend/<locale>/` (or `/static/frontend/` without a locale), so the
  SPA finds its bundles. With several Python packages the assets go to one
  primary web app only: the project package (`settings.py`/`wsgi.py`/`asgi.py`),
  the routing/view modules and a directory name matching the package name score
  highest, `test*` packages are skipped, and a package without such markers only
  gets the first `static/` directory. Before the package metadata is written,
  every `python-*`/`python3-*` runtime dependency is checked against the
  configured
  repositories (`pacman -Si`, `apt-cache show`, `dnf repoquery`, `zypper
  search`); unavailable ones are dropped and logged as `[python] skipped
  unavailable distro dependencies: ...` (on Arch they become `optdepend`), so
  the installer never fails on a package the distribution does not ship.
- **Build-only stubs:** `assets/stub_libraries.json` marks libraries that a
  distribution no longer provides (`family:linker_name` → archive name). Only
  after every package attempt for that `MissingDep::Library` failed does git2pkg
  create an empty static archive in `/usr/local/lib` **inside the container**. A
  static archive satisfies `-l<name>` and `find_library` without adding a
  `DT_NEEDED` entry; a shared stub would leave the packaged binary unstartable on
  a target that has no such library. The archive is never staged into the package
  and never learned as a dependency. If the project really uses a symbol, the
  link fails with `undefined reference` and the build stops; each library is
  stubbed at most once per run. Libraries not listed for the target family are
  never stubbed.

### CMake Finder & Prefix Invariants

- `<Pkg>_DIR` is only set in the error resolver, and only when a
  `find_package` really failed on a missing config file. It is never set when
  CMake ships its own standard `Find<Pkg>.cmake` module (those modules create
  the `<Pkg>::<Pkg>` imported targets that a config file may lack) or when the
  project ships its own classic finder. In both cases the package is resolved
  through `CMAKE_PREFIX_PATH`; a speculative pre-injection for every declared
  `find_package` does not happen. Learned or script-supplied
  `-D<Pkg>_DIR=.../cmake/...` flags are dropped when their prefix is already in
  `CMAKE_PREFIX_PATH` or when they would override a project finder.
- If CMake still reports `Target "..." links to: <Ns>::<Target> but the target
  was not found`, the active `<Ns>_DIR` flag is dropped, `CMakeCache.txt` is
  deleted (compiled objects stay) and the attempt repeats so `Find<Ns>.cmake`
  can create the target. If the project's own `Find<Pkg>.cmake` itself fails and
  a real `PkgConfig.cmake` exists, only the affected `find_package(<Pkg> ...)`
  calls in the project's CMake files are rewritten to `CONFIG` and
  `-D<Pkg>_DIR=<config dir>` is set; a global
  `CMAKE_FIND_PACKAGE_PREFER_CONFIG` is never used, so every other package
  keeps its standard find module.
- The `deps-build/destdir` config is preferred over `/usr`. That deliberate
  pointer is exempt from the cleanup rules so it survives the next attempt.
  Config search is recursive, so multiarch layouts such as
  `/usr/lib/<triplet>/cmake/<pkg>` are covered on Debian and RPM distributions.
- A `Find<Name>.cmake` below `/usr/share/cmake` is CMake's own module and never
  a missing dependency. A finder installed by a package is valid evidence only
  when it sits in a directory named after the module (OpenVDB installs
  `.../cmake/OpenVDB/FindOpenVDB.cmake`). Module collections such as ECM also
  ship finders for libraries they do not contain:
  `/usr/share/ECM/find-modules/FindWayland.cmake` exists while the Wayland
  client libraries are missing, so a finder alone proves nothing. Config files
  and finders below a cross sysroot (`*/sys-root/*`, MinGW packages) are never
  evidence for a native target, and CMake object kinds (`TARGET`, `VARIABLE`,
  ...) are never dependency names.
- `CMAKE_PREFIX_PATH` is assembled at configure time from existing superbuild
  prefixes only; a nonexistent path must never be passed to CMake. The freshly
  built `deps-build/destdir` prefixes (`destdir`, `destdir/usr`,
  `destdir/usr/local`) come first, so `find_package` sees the local static
  dependencies before the system ones. When local dependency prefixes exist,
  `CMAKE_PREFIX_PATH` carries only those local prefixes (nested prefixes are
  skipped) so projects that use `${CMAKE_PREFIX_PATH}/...` as one path string
  work; CMake searches `/usr` and `/usr/local` by default. Only the
  system-only strategy passes `/usr;/usr/local` explicitly.
- A local superbuild (`deps/`, `third_party/`) installs into its own staging
  tree. On a healing round only `CMakeCache.txt` is deleted there, never
  `CMakeFiles/`: the cache holds "not found" results, while `CMakeFiles/` holds
  the compiled objects. Those paths are handed to the main project as
  `CMAKE_PREFIX_PATH` (installed dependency prefixes under `deps-build/` or
  `deps-install/` are found by their `include`/`lib` layout even when their
  directory name is arbitrary; nested prefixes under an already selected one
  are skipped), and a `destdir` staging tree is additionally
  overlaid onto the container root because generated CMake package files
  reference absolute `/usr/local/...` paths. A bundled superbuild provides its
  prefix and `PATH`. CMake configs must match the linkage of the build (static
  vs shared). A project-owned `Find<Pkg>.cmake` is never handed a config
  directory as `<Pkg>_DIR`; it uses the prefix or `CMAKE_PREFIX_PATH` instead.
- Before a CMake build starts, the `find_package(...)` names in the project's
  own CMakeLists are translated through the package table and installed up
  front (`[pre] declared dependencies ...`). This step only installs packages;
  it does not inject `<Pkg>_DIR` flags. Healing is otherwise reactive: the
  first useful error only appears after the dependency build, which costs
  minutes.
- After package installs, `CMakeCache.txt`/`CMakeFiles` are reset. `option(...)`
  flags in `CMakeLists.txt` are applied to system-lib and shared-lib
  strategies. `*_DIR-NOTFOUND` from subproject caches counts only when the name
  appears in an error line of the current run; `Found Git: ...` is not an
  error. CMake configs installed by the superbuild (`deps-build/destdir`) are
  searched before `/usr`, so a system package cannot silently replace the
  version the project built.

### Build Options & Preflight

- Repository URLs entered in the GUI or CLI without a scheme
  (`host.tld/owner/repo`) get `https://` prepended before validation, cloning
  and cache-key creation; the GUI shows the completed URL. Existing `http://`/
  `https://` URLs, local paths, SSH remotes, values with whitespace and values
  with a leading dash are left unchanged and still rejected when unsupported.
- The GUI reads build options after the URL is submitted and shows them in a
  popup before the build starts; when the detection has nothing to offer (no
  declared options, no Python frontend switch and no manual CMake/Meson field)
  the popup is skipped and the build starts directly. Cargo features come from `[features]` in
  `Cargo.toml`; CMake options from `option(...)` in `CMakeLists.txt`; Meson
  options from `meson.options`/`meson_options.txt` (boolean, combo, string).
  Defaults stay preselected and only values that differ from the project
  default are passed. Cargo receives `--features` (and
  `--no-default-features` when a default was unchecked); CMake/Meson receive
  `-DKEY=VALUE`.
- The popup refreshes the cached clone only on an explicit Refresh action and
  keeps choices for options that still exist. Cargo-only projects show no
  manual CMake/Meson field. The Python frontend switch appears only when
  `src-ui/package.json` or `frontend/package.json` exists.
- The CLI exposes the same controls as `--define=KEY=VALUE` (repeatable),
  `--feature=NAME` (repeatable) and `--without-frontend`.
- `--preflight` (CLI) and the GUI "Check requirements" action read declared
  minimum versions from CMake, Meson, Cargo, `pyproject.toml` and frontend
  `package.json`, then compare them with the target container. Exit code 0
  means satisfied, 3 means a declared requirement is not satisfied, 2 means
  the preflight itself failed. The report is advisory: Rustup may still heal a
  too-old Rust toolchain during the build. The target is never switched
  automatically and no repository is mixed in.

### Build Orchestration & Healing

- Static switches from a project's own build script are only relaxed for the
  system-libraries strategy when no bundled deps prefix is in play. If CMake
  nevertheless inspects a static archive with `GetPrerequisites`/`ldd`, the
  relaxed switches are restored and the build retried - a static-only prefix
  cannot satisfy a shared request.
- Every run writes its complete log to a temporary file
  (`$TMPDIR/git2pkg-run-<millis>-<pid>.log`, normally `/tmp`), from the very
  first line on. The forwarding thread writes a line before the GUI/CLI
  receives it, so the file is always at least as complete as the live view. The
  GUI keeps only a bounded live buffer (8 MiB, whole lines from the front);
  "Save log", "Copy log" and the automatic save before a retry read the run
  file, but keep the established target name
  `git2pkg-build-<repository>-<attempt>.log`. The CLI copies the run file into
  its workspace log when the workspace is known. The temporary file is removed
  when the owning process ends or a new attempt starts; stale files of dead
  processes are cleaned up, files of still running processes are never touched.
- Compiled build output is kept in `~/.cache/git2pkg/objects/<key>/` for
  `(URL, commit, family, image, strategy)`: `src/build`, `src/target`,
  `src/deps/build`, `cargo-target`, `cargo-home`, `ccache`, `go-cache`,
  `node_modules`/`.pnpm-store` of the project and of frontend side tracks. A
  following run restores them before the build, so it continues with existing
  objects instead of starting at zero; restored top-level `CMakeCache.txt`
  files are dropped so the configure step follows the current flags while the
  compiled objects stay, and configuration retries still delete only
  `CMakeCache.txt`. The engine schema is never part of the key. The guard saves
  before a successful workspace cleanup and on failure/cancel, and keeps the
  three newest entries within 8 GB.
- The dependency cache key is built from URL, commit, family, image and the
  project's effective deps flags (`project_cmake_flags` plus `cmake_compat`,
  `cstdint_fix`, `skip_deps`). `RECIPE_SCHEMA_VERSION` is not part of it, so an
  engine update never discards built superbuild dependencies.
- A root `Cargo.toml` that is only a virtual workspace whose members all live
  below one subdirectory is a component, not the application: when a
  `Makefile`, `CMakeLists.txt`, `meson.build` or `configure` exists next to it,
  that native build system wins (a Rust library folder beside a C/C++
  application). A single-letter revision tag such as `r2.45.1` names version
  `2.45.1`.
- A root `Makefile` that only runs packaging or release helper scripts does
  not describe the application build: a CMake project in `src/` still wins over
  it, is configured with `cmake -S src -B build`, and its manifest supplies
  options, version requirements and project version. A Makefile that invokes a
  compiler or build tool keeps winning as a normal Make project.
- Meson is configured with `--buildtype=release` and
  `--wrap-mode=nodownload`: without the build type Meson defaults to debug
  (`-O0`), and the stripped binaries stay about twice as large as the
  distribution's. Optional fallback subprojects are not downloaded during a
  build, while subprojects shipped in the repository still work. Man pages are
  staged gzipped (`gzip -9n`), as every distribution package ships them; the
  RPM spec then finds nothing left to compress. If the source contains `.scd`
  files or `scdoc` in a `meson.build`, `scdoc` is pre-installed so the
  project's man pages are actually generated. Only an explicit Meson
  `ERROR: Dependency ... not found` names a required missing dependency;
  `Run-time dependency ... found: NO` in a successful configure is an optional
  feature and is not installed. If a
  required dependency exists only as a downloadable fallback, the wrap error
  names it and the distribution package is installed instead.
- A linker error where a static archive references another archive
  (`undefined reference` together with `.a(`) is retried once with
  `-Wl,--start-group` in `CMAKE_EXE_LINKER_FLAGS` and `-Wl,--end-group` in
  `CMAKE_CXX_STANDARD_LIBRARIES`. GNU ld then rescans the archives, so the
  order in which a project lists them no longer matters. Existing linker
  flags are merged, not overwritten; `CMakeCache.txt` is rebuilt and compiled
  objects stay.
- Cargo feature recovery: when a Cargo build fails and an `error:` line itself
  names a command such as `cargo build --features sqlite` (or
  `--all-features`), the run retries once with exactly those flags and stores
  them in the build recipe (`BuildRecipe::cargo_features`). A normal
  `cargo build --release` stays byte-identical - the flags only appear after a
  failure with an explicit hint, never guessed, because many crates have
  mutually exclusive features.
- Healing rounds start at 5 per strategy and extend while dependencies are
  actually resolved, up to `GIT2PKG_MAX_HEAL_ROUNDS` (default 20, clamped to
  1-200). A round without progress switches to the next strategy instead of
  looping. Each round with progress logs
  `[retry] round X/Y - N new dependencies resolved`. The verified packages stay
  in the pre-install list of every later attempt, and a GUI retry with the next
  strategy reuses them too as long as family, package manager and container
  image are unchanged (`target_package_key`); the list is logged as
  `[pkg] keeping N verified package(s) from the previous attempt`. The GUI stores
  the list together with the selection (repository URL, target family, release)
  and drops it as soon as either changes, so it never reaches another project or
  another target. A retry never repeats a strategy that already failed, and a
  strategy whose precondition is missing (no repository build script for the
  target, no local `deps/` tree) is skipped before any build; when no applicable
  strategy is left, the GUI offers no further retry.
- Failures are classified (dependency, version/ABI, bundled dependency,
  source/compiler, packaging, no artifact, empty package, toolchain). Before an
  unknown or source failure is reported, a concrete requirement gap in the
  output (a minimum Node.js version or a missing `/usr/share/...` file) is
  logged with newer release images of the same family. The target is never
  switched automatically and no extra repository is mixed in. If no
  dependency pattern remains and the failure is a source or packaging error, the
  build stops with a clear diagnosis instead of trying more packages. The
  generated scripts set the markers `__GIT2PKG_NO_ARTIFACT__` and
  `__GIT2PKG_EMPTY_PACKAGE__`, which take precedence over text patterns, and a
  failed `cargo build` aborts explicitly instead of leaving the install step to
  report "no binaries". When the distro `rustc` is older than the project's MSRV
  (`rustc X is not supported`, `requires rustc`, or an unreadable lock file
  version 4), the build is retried once in the same run with a current stable
  toolchain via rustup. The same applies to C++: a compiler that rejects a C++23
  feature (`compiler doesn't support std::...`, missing
  `__cpp_lib_ranges_to_container`) makes git2pkg install the newest `g++` the
  distribution offers (Ubuntu 24.04: `g++-14`) and export `CC`/`CXX` before the
  retry. Cargo projects install `cargo`/`rustc` up front. A Cargo too old for
  `edition2024` is treated as an outdated toolchain and retried with stable
  Rust via Rustup.

- Strategy profiles marked "incomplete" are skipped, but if every strategy is
  marked for a repository the markers are cleared and one real attempt runs
  instead of failing without a build. CMake and Meson projects without install
  rules (or with empty install rules) stage their built ELF programs to
  `/usr/bin` and shared libraries to `/usr/lib` as a generic fallback; internal
  CMake probe binaries in `CMakeFiles/` are never treated as programs.
- Before a CMake build starts, the declared `find_package(...)` names are
  installed up front; finder and prefix handling is in the CMake subsection
  above.
- For CMake projects the `-D` switches are also read from the project's own build
  scripts (any `*.sh` in the root that names neither another platform nor another
  distribution; container, CI and packaging/variant helper scripts such as
  `create-*`, AppImage, Flatpak, Snap, bundle, deploy, installer and package
  scripts are ignored, and a switch that appears with different values in
  different branches is dropped rather than guessed). Cross-compilation and
  install-RPATH switches (`CMAKE_SYSTEM_NAME`, `CMAKE_SYSTEM_PROCESSOR`,
  `CMAKE_BUILD_WITH_INSTALL_RPATH`, `CMAKE_INSTALL_RPATH`) are never taken from
  helper scripts.
  Many projects document their intended configuration only there; flags that set
  install paths, the build type or `DESTDIR` stay with git2pkg, and values that
  need shell variables are skipped. Shell control structures are respected:
  `case` and loop blocks are skipped, and `if` branches guarded by developer,
  test, debug, release or signing mode variables are skipped (their `else`
  branch is read as the default), while flags inside ordinary build
  configuration conditions are kept. The same switches are also read from the
  project's CI files (`.github/workflows`, `.gitlab-ci.yml`);
  jobs whose `runs-on` names another platform are skipped, so only Linux intent
  is used, and developer/QA workflow files (lint, tidy, format, coverage,
  analysis, docs) are ignored.
  Developer and quality switches (`*_CLANG_TIDY`,
  `CMAKE_COMPILE_WARNING_AS_ERROR`) are not distribution build configuration
  and are ignored.
- Autotools projects without a pre-generated `configure` run their own
  `./bootstrap` or `./autogen.sh` first (GNU projects fetch gnulib there), then
  `autoreconf -fi`. The rustup healing only applies to Cargo projects - learned
  build fixes must never install a Rust toolchain for a C/C++ build.
- When the project's own build script runs (`RepoScript`), it is given
  `DESTDIR=/work/out`, `PREFIX=/usr` and `CMAKE_INSTALL_PREFIX=/usr` so that it
  installs into the staging tree. If it produced an install tree (`destdir`,
  `staging`, `install` with `usr/`), that tree becomes the package content;
  harvesting loose executables is only the fallback. A test runs the generated
  step through `bash -n`, because it is a heredoc-heavy snippet.
- Repositories that ship their own upstream bootstrap (`x.py` plus
  `src/bootstrap` in the repository root, for example the Rust compiler) are not
  normal Cargo projects: a plain `cargo build` fails on nightly features and a
  missing bootstrap configuration. Such trees are configured with
  `./configure --prefix=/usr --set llvm.download-ci-llvm=true` and built /
  installed through `./x.py build|install --stage <n>`; the stage defaults to 1
  and can be overridden with `GIT2PKG_BOOTSTRAP_STAGE`. The extra packages they
  need (curl, xz, zlib, OpenSSL) are installed only when those marker files
  actually exist.
- Parallelism is bound to memory (`g2p_jobs`): at most one compile job per 2 GB
  of RAM, never more than CPU cores. Sixteen parallel C++ compilations on an
  8 GB machine end in the OOM killer, which looks like a compiler error in the
  log.
- After package installs, missing CLI tools are resolved through the package
  manager file database.
- Unresolvable (often optional) CMake modules do not abort a build when other
  dependencies were resolved in the same round; the build is retried.

### Shell Scripting & Container Invariants

- Generated scripts run with `set -e` and `set -o pipefail`; never end a pipeline
  with `head` (`find … | head -1` dies with SIGPIPE/141). The same applies to
  every stage that stops reading early - `awk … exit`, `grep -q`, `sed … q`: the
  writer gets SIGPIPE and `pipefail` turns it into a failed step (measured: up
  to 7 % of runs under load). Read the whole input
  (`awk '$1 == s && !found {…; found = 1}'`) or feed the consumer from a
  variable instead of a pipe. Use `find … -print -quit` or `grep -m1`. Probes
  that may legitimately find nothing - for example the `.desktop` files of a
  package that has none - end with `|| true`; `tar` and `cpio` otherwise exit 2
  and the log shows a false `[err] exit code 2` even though the check passed.
- **Log language policy:** static UI text is localized in five languages
  (`src/gui/i18n.rs`), but live build logs are English technical diagnostics
  (`[learn]`, `[warn]`, `[strategy]`, `[retry]`, `[cmake]`, ...). Do not add new
  German log strings; the strategy display names in the GUI come from
  `Texts::strategy_label`, while `BuildStrategy::label()` is the English
  canonical name used in logs and stored profiles. The headless CLI always
  builds its texts with `Language::En`, so a log sent in a bug report is English
  on every desktop; the GUI keeps `Language::detect()`.
- Generated CMake PKGBUILDs use `set -eo pipefail` in `build()` so
  configure/compile errors abort immediately.

- **Old targets warn, they are not blocked:** a target below the tested matrix
  (Debian < 13, Ubuntu < 24.04, Fedora < 44, openSUSE Leap < 16; rolling releases
  never) logs one `[warn]` line at build start and shows the same text under the
  target field in the GUI. The build still runs; the warning exists so a failure
  from the old toolchain is not mistaken for a missing package.

### Packaging, Assets & Versioning

- **Install rules are authoritative:** git2pkg installs what the project's own
  `cmake --install`, `meson install` or `make install` installs. Build flags
  that a distribution adds in its own recipe - disabling an auxiliary upstream
  binary, forcing a system library instead of the bundled copy - are not
  replicated. A size difference to the distribution's package is therefore
  expected and is not a defect.
- **Asset staging:** the project's own `.desktop`, `.metainfo.xml`/
  `.appdata.xml` and `.mime.xml` files are installed as a fallback only when
  the project's install rules did not already install desktop entries; source
  variants (CLI, embedded, server, ...) must not become extra menu entries.
  `.in` templates lose the suffix and `@VERSION@` and `@DATE@` are replaced
  from the project version and the build date; any remaining `@NAME@`
  placeholder is reported as a warning.
  Icons are placed in the `hicolor/<W>x<H>` directory measured from the file; an
  image is never copied into a differently named size directory (a 1024x1024
  icon in `128x128` is a wrong statement, not a fallback). A failed build also
  reads `*-err.log`/`CMakeFiles/CMakeError.log` of ExternalProject subprojects
  and `*_DIR-NOTFOUND` from their `CMakeCache.txt`, because the main log often
  ends at `Error 1` without the actual cause. The headless CLI writes the
  complete run to `builds/<id>/git2pkg-build-<repo>-1.log` before the workspace
  is cleaned up.
- **Runtime dependency metadata:** a package that stages files under
  `usr/share/icons/hicolor/` depends on `hicolor-icon-theme`. Libraries that a
  program only loads with `dlopen` are found by scanning the staged ELF files
  for complete sonames; they are resolved through the target's package database
  and emitted only as optional dependencies (`optdepends`, `Recommends`), never
  as hard `Depends` - a heuristic must not make a package uninstallable.
  `zypper` has no reliable file-to-package lookup, so the scan stays with the
  hard dependencies there. In Debian containers `apt-file update` must run
  without `-qq`: the quiet form leaves an empty cache and every later lookup
  fails.
- **Install action:** the GUI "Install now" action refreshes the package index
  before installing (`apt-get update`, `dnf --refresh`, `zypper refresh`); on
  Arch it runs only `pacman -U` and never a partial `pacman -Sy`. A failed
  refresh is logged but does not stop the install, and a remaining mirror/404
  failure becomes a readable hint in all five
  languages. A failed install is shown as a failure, never as success: a file
  conflict names the owning package and the remove command for pacman, apt,
  dnf and zypper, and an install started in a terminal is reported as started
  (result unknown), not as finished.
- **Debian metadata:** `Depends` keeps one entry per package with the highest
  version floor and drops duplicates. Optional dependencies are only versioned
  sonames the binary does not already link; 32-bit hits are ignored. Debian
  packages ship `copyright`, `changelog.Debian.gz` and `Installed-Size`.
- **Staged terminfo:** an entry under `usr/share/terminfo/` that the target's
  ncurses package already owns (`pacman -Qo`, `rpm -qf`, `dpkg -S`) is dropped
  from the package; shipping it makes every install fail with a file conflict.
- **Staged shared libraries:** a shared library under `usr/lib` or `usr/lib64`
  whose path another distribution package already owns, or whose SONAME is
  already provided by the system loader cache (`ldconfig -p`), is dropped
  before packaging (for example a vendored zlib/zstd copy installed into the
  wrong library directory); the runtime dependency is still derived from the
  ELF SONAME. Project-owned libraries stay.
- **System files:** man pages under `man/man[1-9]/` and the standardized
  `packaging/{udev,polkit,systemd,sysusers,modprobe}` layouts are staged into
  the package. Every family uses `/usr/lib/udev/rules.d` and
  `/usr/lib/systemd/system`; Debian keeps `/etc/modprobe.d` and
  `/etc/modules-load.d`, the others use `/usr/lib/...` for those too. PolicyKit actions are found generically: every `*.policy`
  below the source tree is staged to `/usr/share/polkit-1/actions/` when its
  content contains `<policyconfig` and `<action `, excluding test, vendor and
  build directories; an action the package already installed under the same
  name is never overwritten. A `packaging/modprobe/*.conf` with a modprobe
  directive goes to `modprobe.d`, a bare module list to `modules-load.d`.
  Systemd units whose `Exec...` path is neither staged nor provided by the
  container are skipped with a `[pkg]` warning. Helper programs are never
  guessed and no maintainer scripts are generated: udev, sysusers and
  modules-load take effect on the next boot.
- Generated package filenames include a filename-safe target label such as
  `debian-13` or `ubuntu-24.04` (for example
  `name_1.0_amd64-ubuntu-24.04.deb` and
  `name-1.0-1.x86_64-fedora-45.rpm`), so artifacts for different target images
  do not overwrite each other.
- Generated Arch packages (`.pkg.tar.zst`) are assembled directly with `bsdtar`
  from `.PKGINFO`/`.MTREE`, because `makepkg`'s `fakeroot` step is unreliable
  inside root containers. In-tree `PKGBUILD` files still use `makepkg`. Debian
  packages compute `Depends` via `dpkg-shlibdeps` (the temporary
  `debian/control` needs a `Source:` stanza or the parser refuses to run); RPM
  packages use `AutoReqProv`, ignore standard RPATHs (`QA_RPATHS=0x0001`) and
  compress man pages before the `%files` list is generated. The shared staging
  step strips programs and libraries for every format (`usr/bin`, `usr/sbin`,
  `usr/lib`, `usr/lib64`, `usr/libexec`); the generated RPM spec repeats the
  strip because Fedora's `__os_install_post` runs `brp-strip` while openSUSE's
  chains only `brp-compress` and `brp-suse`. The target libdir
  and `CMAKE_INSTALL_PREFIX=/usr` are passed explicitly (`/usr/lib64` on
  Fedora/openSUSE) so installed files land where packages expect them and
  binaries can find their libraries. Packages that contain executables under
  `usr/bin` drop development-only artifacts afterwards (`usr/include`, `*.a`,
  `*.la`, `*.pc`) unless they ship their own shared library; such files almost always come from vendored libraries (for
  example an embedded test framework) and belong in a separate -dev package. An
  unversioned `libfoo.so` linker symlink is removed only when the package keeps
  a versioned `libfoo.so.*` and none of its own ELF files lists the bare name as
  `NEEDED`, so a program that loads the library at runtime keeps it. Projects that
  ship their own `debian/` directory are packaged with `dpkg-buildpackage` using
  that recipe - package name and version come from `debian/control` and
  `debian/changelog`, and `dh` handles layout, `Depends` and documentation. If
  that fails (for example missing build dependencies), the generated path runs
  unchanged. The same applies to a project-provided `*.spec`: RPM packaging then
  runs `rpmbuild` with that spec (name and version are read from it), and falls
  back to the generated spec when the native run fails.
- Project versions are read from Cargo, CMake, `pyproject.toml`,
  `AC_INIT`/`PACKAGE_VERSION`, then Git tags. Prefixed tags (`jq-1.8.2`) are
  recognized, and placeholders such as `%{myver}` do not hide the version.
  Characters a format rejects are normalized to dots (`_` included), so
  `tool_1_2_3` becomes `1.2.3` and Debian, RPM and Arch agree on it. The
  clone is shallow, so tags are fetched separately
  (`git fetch --tags --depth=1`); a tag directly at `HEAD` wins, otherwise the
  newest version tag is used (stable releases before alpha/beta/rc). If `HEAD`
  is not exactly at a tag, the version gets a snapshot suffix
  (`.r<commits>.g<hash>`, or `.g<hash>` when the shallow history cannot count),
  so an untagged `main` is never mistaken for the release. Untagged
  checkouts without a manifest fall back to `0.1.0`. Prerelease versions must
  sort *below* the final release in every package format, otherwise the later
  final version counts as a downgrade: Debian and RPM use the tilde
  (`0.2.0~alpha.39`), Arch appends the marker without a separator
  (`0.2.0alpha.39`), because `pacman` rates `0.2.0.alpha.39` as newer than
  `0.2.0`. The shared helpers `split_prerelease`/`tilde_version`/
  `arch_version` in `src/core/packaging/mod.rs` handle this.
- For local Arch builds use `makepkg -sc`: `-c` removes the `src/` and `pkg/`
  work directories after a successful build, so only the finished package
  remains. `makepkg -sic` additionally installs it.

### Targets, Images & Caching

- A target can name a release explicitly: `--target=debian:13`,
  `--target=ubuntu:24.04`, `--target=fedora:45`, `--target=opensuse/leap:16.1`.
- The part before the colon decides the family (package manager, package
  format) and the whole string is used as the container image, so a package
  built on any host matches that release's ABI. The GUI offers the same choice
  as "Target release" next to the format dropdown for the current session; the
  picker is described below. Without a tag the family default stays
  (`debian` = Debian stable). An unknown `--target` value or repository is
  rejected instead of silently falling back to the host or guessing an image. A
  rolling release such as openSUSE Tumbleweed uses its own image. An unsupported
  host distribution is never mapped to a foreign family: the build aborts with a
  diagnostic, and only an explicit target lets it run.
- The GUI release picker is a free text field with presets. A preset names the
  official image and the derivatives it also serves (Mint, Pop!_OS, MX,
  CachyOS, Manjaro, EndeavourOS, AlmaLinux, Rocky, Slowroll); the image tag is
  what is stored and passed to the container. Any valid image tag can be typed
  (`debian:sid`, `almalinux:9`), and a tagless image such as
  `opensuse/tumbleweed` is a complete target that resolves to the SUSE family.
  The picker is always empty when the GUI starts: the target format and release
  belong to a session, are never restored from the settings, and the host
  detection decides what the window shows.
- The combined "Debian / Ubuntu" target entry builds the Ubuntu target on
  Ubuntu-derived hosts (`ID` or `ID_LIKE` naming Ubuntu); an explicit release
  selects the image, and `--target=mint` / `--target=linuxmint` are aliases for
  the Ubuntu target.
- A specific Git ref can be built with `--ref=<tag|branch|commit>`; without it
  the default branch is used. The GUI builds the default branch and keeps no ref
  field. The ref is fetched shallow and checked out in the build workspace after
  the cache copy, never in the shared repository cache; submodules are updated
  at that ref. A tag at `HEAD` keeps the exact release version, a branch or
  commit gets the snapshot suffix.
- The container image follows the host distribution **and its version**: Debian
  13 builds in `debian:13`, Ubuntu 26.10 in `ubuntu:26.10`, Linux Mint in its
  upstream Ubuntu release (`/etc/upstream-release/lsb-release`), Fedora in
  `fedora:<version>`, openSUSE Leap in `opensuse/leap:<version>`. Rolling
  releases stay on `latest`. Otherwise a package built against a newer glibc
  cannot be installed on the host (Mint 22.3 = Ubuntu 24.04, while
  `ubuntu:latest` already had glibc 2.43). Version-pinned images are never
  replaced by a family builder image.
- SUSE base setup refreshes zypper metadata before installing the base
  packages and requests the `pkg-config` capability, which Leap 15.6 provides
  as `pkg-config` while newer releases provide it through `pkgconf-pkg-config`.
  The rolling images (Tumbleweed, Slowroll) also run a non-interactive
  `zypper dup` without `--allow-vendor-change`; fixed releases never upgrade in
  place.
- Optional prebuilt builder images (`git2pkg-builder:arch`, `:debian`,
  `:fedora`, `:suse`) carry the complete toolchain and are built with
  `packaging/builders/build.sh`. When one exists locally, git2pkg uses it
  instead of the bare base image and skips the package installation at the
  start of the build; project-specific extra packages are still installed. A
  pre-install step that fails refreshes the package database once and retries,
  because a prebuilt image can name a version the repository no longer offers
  (404 on rolling releases). The
  images are optional - without them everything works as before.
- Cache and default output folders require a non-empty, absolute `HOME` and
  never fall back to `/tmp` or to a relative path.
- GUI settings live in `$XDG_CONFIG_HOME/git2pkg/settings.json` when that
  variable is absolute, otherwise in `$HOME/.config/git2pkg/settings.json`. A
  relative or empty base is ignored; without an absolute base settings are
  neither read nor written.
- An explicit family target keeps the host's pinned image only when the
  concrete host distribution matches (`debian` vs `ubuntu`/Mint/Pop!_OS,
  `fedora` vs AlmaLinux/Rocky/RHEL). RHEL-family pinned images use
  `almalinux:N`, `oraclelinux:N`, `rockylinux:N`,
  `quay.io/centos/centos:streamN` and
  `registry.access.redhat.com/ubiN/ubi`.
- Persistent Git clones live in `~/.cache/git2pkg/repos/repo-<repo_hash>/` and
  are refreshed to the remote default branch (`origin/HEAD`) and updated in
  place. The update is fail-closed: a failed `fetch`, `remote set-head`,
  `reset --hard` or `clean -fdx` aborts the build instead of silently using a
  stale or tampered `origin/HEAD`. Before the copy, the cache must pass
  `git fsck --connectivity-only` and have a clean `git status --porcelain`
  (submodules ignored); the workspace copy must resolve to the same commit.
  A requested ref is checked out from `FETCH_HEAD` and verified against
  `FETCH_HEAD^{commit}` (and character-for-character against the given id for a
  full commit), so the built tree is exactly the verified commit. Host-side Git
  runs with `-c core.fsmonitor=false -c core.hooksPath=/dev/null`; local config
  keys that can execute a command (`core.sshCommand`, `credential.helper`,
  `filter.*`, `submodule.*.update`, includes) are removed before the update, and
  submodules are forced to checkout mode. Two opt-in
  switches harden provenance: `--require-signature` refuses the build unless
  `git verify-tag`/`git verify-commit` accepts the tag or commit with a key in
  the user's GPG keyring; `--isolated-source` materializes the verified commit
  with `git archive`, so the workspace has no
  `.git`, hooks or local Git configuration. Both are CLI switches; the GUI
  form has no checkbox for them. A submodule repository is
  materialized as a verified working tree and then has its Git metadata
  removed. Before the tree is extracted, the package version is resolved from
  the verified cache and stored next to the workspace source, so an isolated
  build keeps the tag-derived version. Projects that call `git describe`
  during their build need the normal mode, so both switches stay opt-in. Submodules
  are initialized shallow and in parallel
  (`git submodule update --init --recursive --depth=1 --jobs=4`) because only
  the working tree is needed - the Rust compiler clone drops from roughly 15 GB
  to 5 GB and the clone time from about 15 to 8 minutes. Tags are fetched
  separately for the shallow clone. Build workspaces use the separate prefix
  `~/.cache/git2pkg/builds/build-<unix_millis>-<pid>/src/` and are complete
  independent copies (no symlink or shared clone). The exit dialog option
  "Delete everything" first asks for confirmation (it removes stored
  dependencies and compiled objects, so the next build starts from scratch),
  then cancels the active build and stops build
  containers, then wipes the complete `~/.cache/git2pkg/` tree (including
  `repos/`), using a short-lived container if root-owned artifacts remain.
  After a successful build the GUI asks once whether to keep or delete the clone
  cache of that repository, naming its size; the removal rebuilds the exact
  `repo-<hash>` path from the URL and refuses a symlink. Every start (GUI and
  `--cli`) and every finished build also runs a silent-age cleanup: build
  workspaces older than 24 h whose process is gone are removed, clones unused for
  14 days are removed, and the clone cache is capped at 2 GB / 20 entries (oldest
  first, the newest entry always stays). A used clone gets a fresh
  `.git/git2pkg-used` marker, and one `[cache] auto-cleaned N stale cache
  entries (X freed)` line reports the result. Compiled objects live in
  `~/.cache/git2pkg/objects/` (three newest, 8 GB, 14 days) and are removed by
  the "Delete everything" exit option. Run logs are temporary files under
  `$TMPDIR`, never part of the durable cache.
  Learned mappings in `~/.config/git2pkg/learned_mappings.json` are never
  touched by cache cleanup; only verified build recipes are reused. Recipes and
  their saved package names are scoped to the target distro family, so an Arch
  recipe never leaks into a Debian build. Every recipe carries
  `recipe_schema_version` (`RECIPE_SCHEMA_VERSION`); a recipe from another or a
  missing version is ignored on lookup, logged as
  `[learn] refreshing outdated recipe for '<key>'` and rewritten by the next
  successful build, so an engine update never needs a manual reset. The file
  itself carries `schema_version`: when it differs from the current value, the
  load migrates it - verified dependency knowledge and verified healing rules
  stay, while build recipes, failed-strategy markers and the negative cache are
  dropped and unverified or invalid entries (`loading`, `reading`, `name`, ...)
  removed. One `[learn] migrated learned state to schema vX (kept N verified
  rules, cleared stale recipes/failures)` line reports it.

---

## 2. Strict Scope & Non-Goals

`git2pkg` is exclusively for **native Linux desktop and CLI applications**.

Strictly out of scope — never add support or special cases for:

- Embedded / microcontroller toolchains
- IDE plugins
- Mobile apps
- Web apps

Do not add repository-specific or product-specific hacks to make such projects
build. Generalize all changes to build systems, file structures and error
classes instead; section 4, rule 2 is authoritative.

Repo build scripts are selected by target distribution family (`arch`, `debian`,
`fedora`, `suse`); scripts naming another distribution or a foreign OS are
ignored. The dependency table in `assets/default_mappings.json`, the stub table
in `assets/stub_libraries.json`, the Python table in
`assets/python_packages.json` and `distro_package_name` are generic library
metadata (CMake module names, pkg-config identifiers and removed libraries
mapped to distro packages or build-only stubs) and are explicitly allowed; they
apply to every project and never special-case one.

Positioning is deliberately narrow: never claim that `git2pkg` builds "any" or
"all" projects. Keep the support matrix in the user documentation accurate and
speak of "supported projects", not universal support. Do not add feature promises to
release notes or the repository description. A public repository does not imply
Linux support: projects that officially target only Windows/macOS, or whose
Linux build is explicitly a community or unsupported port, are outside the
support matrix. URL-based warnings, blocklists and project-name lists are
prohibited by rule 2.

---

## 3. Repository Map (see Cargo.toml for current version)

### Entry points

- `src/main.rs` — application entry point, GUI/CLI dispatch
- `src/cli.rs` — headless CLI (`--cli <url> --target=... --ref=...`,
  `--define`, `--feature`, `--without-frontend`, `--preflight`); Ctrl-C cancels
  the build through the normal cancel flag and removes its container

### Core logic

- `src/core/mod.rs` — core module exports
- `src/core/container.rs` — container lifecycle, build loop, retry strategies,
  cleanup, cache handling, progress events
- `src/core/resolver.rs` — dependency analysis, package mappings,
  learned profiles and build recipes
- `src/core/detector.rs` — build-system detection and project fingerprinting
- `src/core/python.rs` — Python runtime requirements from `pyproject.toml`,
  mapped to distro packages
- `src/core/distro.rs` — host/target distribution detection and package-manager
  metadata

### Packaging

- `src/core/packaging/mod.rs` — shared packaging context and script generation
- `src/core/packaging/arch.rs` — Arch/CachyOS `.pkg.tar.zst`
- `src/core/packaging/debian.rs` — Debian/Ubuntu/Mint `.deb`
- `src/core/packaging/rpm.rs` — Fedora/RHEL and openSUSE `.rpm`
- `src/core/packaging/verify.rs` — package verification
- `packaging/PKGBUILD` — Arch source package template
- `packaging/git2pkg.spec` — RPM spec for Fedora/RHEL/openSUSE
- `packaging/build-rpm.sh` — local RPM build helper
- `packaging/git2pkg.desktop` — desktop launcher
- `debian/` — Debian/Ubuntu packaging (`dpkg-buildpackage`)

### GUI

- `src/gui/mod.rs` — GUI module exports
- `src/gui/app.rs` — **the main GUI**; never create `src/ui.rs` as the primary
  GUI module
- `src/gui/i18n.rs` — EN/DE/TR/ES/FR string catalog
- `src/gui/settings.rs` — persisted settings
- `src/gui/fonts.rs` — embedded Noto Sans / Noto Sans Mono fonts

### Assets — protected

- `assets/app_icon.png`
- `assets/ui/creator_logo.png`
- `assets/ui/made_for_linux.png`
- `assets/badges/` — badge assets (currently `opencode-deepseek.svg`, built from the
  official OpenCode mark and the DeepSeek wordmark)
- `assets/default_mappings.json`
- `assets/python_packages.json` — Python distribution → distro package
  overrides, optional/heavy names and extras; generic library metadata
- `assets/healing_rules.json` — declarative healing hypotheses (regex
  `pattern`, optional `build_systems`, one generic `action`: env append, cmake
  flag, pre-configure command, job limit); generic, no project names
- `assets/stub_libraries.json` — build-only stub candidates per family
  (`family:linker_name` → archive name); generic library metadata.
- `assets/NotoSans-Regular.ttf`
- `assets/NotoSansMono-Regular.ttf`

### Screenshots (not protected)

- `assets/screenshots/` — README views of the GUI in real use (920×680, English
  file names). They show a running build, a finished package, the target release
  selection and the info dialog. Regenerate them from a real build instead of
  editing them.

### User documentation

- `README.md`, `README.de.md`, `README.tr.md`, `README.es.md`, `README.fr.md`
- `docs/how-it-works.md` — the step-by-step technical guide (EN), plus
  `docs/how-it-works.{de,tr,es,fr}.md` with the same text. A change to the guide
  updates all five files (rule 4), like the READMEs
- `SECURITY.md` — the security policy (EN), plus `SECURITY.{de,tr,es,fr}.md`
  with the same text. A change to the policy updates all five files (rule 4).
  GitHub shows the English file in the repository's Security tab
- `CONTRIBUTING.md`
- `LICENSE` (GPL-3.0-or-later)

### Agent documentation

- `AGENTS.md` — durable rules for all AI coding agents (this file)
- `CLAUDE.md` — relative symlink to `AGENTS.md`

### Automation / installation

- `.github/workflows/release.yml` — release workflow (tag push → GitHub Release)
- `.github/workflows/ci.yml` — QA workflow (`fmt`, `clippy`, `test`, release build)
- `.github/ISSUE_TEMPLATE/build_failure.md`
- `.gitlab-ci.yml`
- `scripts/test-corpus.sh` — manual smoke corpus; pass repository URLs as arguments
- `debian/` — Debian/Ubuntu native packaging
- `install.sh`, `uninstall.sh`

---

## 4. Mandatory Engineering Rules

1. **100 % deterministic.** No AI APIs, no LLM calls, no external API calls in
   the program. No overengineering. Extend existing modules cleanly.
2. **No hardcoded project names or repository-specific special cases in Rust
   code.** No product names, repository URLs or concrete test project names in
   `src/` or tests. Use neutral placeholders such as `example-app`,
   `sample-tool`, `example.invalid`. Every fix must generalize to build systems,
   file structures or error classes. The single documented layout exception is
   the upstream bootstrap (`x.py` plus `src/bootstrap`, described in section 1):
   it is detected by file layout, not by project name or URL, and only installs
   the extra packages and runs the project's own `x.py`.
3. **Strict asset protection.** Never modify, overwrite or regenerate existing
   PNG assets (`assets/ui/made_for_linux.png`, `assets/ui/creator_logo.png`,
   `assets/app_icon.png`) unless the user explicitly orders that exact asset
   change. Do not rename or swap assets.
4. **Multilingual documentation.** Whenever a user-facing feature, scope or
   support statement changes, update all five READMEs, all five
   `docs/how-it-works.*.md` files and all five `SECURITY*.md` files consistently
   (`EN`, `DE`, `TR`, `ES`, `FR`).
5. **Mandatory `AGENTS.md` maintenance.** Every AI coding agent working on this
   repository MUST keep `AGENTS.md` (and therefore the `CLAUDE.md` symlink)
   permanently up to date whenever new files or modules are added under `src/`,
   engineering rules or workflows change, or a major milestone is reached
   (for example `beta.1`, `rc.1`, `v1.0.0`). Do NOT bloat `AGENTS.md` with minor
   bugfix history; that belongs in Git commits.
6. **Feature-freeze guard.** During the `v0.2.0-alpha.*`/`beta` stabilization
   phase, stop the maintainer before implementing a request that adds a new
   feature, a new option, a new integration or an expanded support scope. State
   clearly that it is a new feature, point to the stability/feature-freeze goal,
   and ask for explicit confirmation. **Even an explicit request must be refused
   if the agent judges that it would endanger the stability or reliability of
   `git2pkg`; explain the risk and offer a safer alternative or defer the change
   until after `v1.0.0`.** Bug fixes, robustness, tests, documentation
   corrections and packaging fixes are not new features. Only proceed after an
   explicit "yes" and only when the change is stability-neutral.
7. **Verify before answering.** Before answering any question, check the
   statement instead of reciting it from memory. Read the code, file or
   documentation, or run the read-only command that settles the question, and
   name the evidence (`file:line`, command output, official documentation).
   Never present a guess as a fact: if something cannot be verified, say so
   explicitly and mark it as unverified or open. This applies to every answer,
   not only to code changes, and also to the agent's own earlier statements -
   correct them as soon as evidence contradicts them. A quick check is always
   cheaper than a wrong answer.

8. **English-only repository.** Every file is written in English: code comments,
   doc comments, generated shell snippets, scripts, packaging files, CI
   configuration and release notes. The only exceptions are the files covered by
   rule 4 and `src/gui/i18n.rs`, which *is* the five-language UI catalog. These
   translations do not imply maintainer support in every language: support is
   German, Turkish and English, and other languages may be limited to English.
   Build logs, diagnostics and test function names are English as well. A German
   string in a log line or a CLI message is a bug.

9. **Maintainer authorization.** The maintainer decides who does what. No agent
   may add or change a rule, edit a file, run a build or test, delete data, or
   push a commit, tag or release without the maintainer's explicit prior
   approval. When an agent believes a rule addition or any action is needed, it
   must ask first and wait for an explicit yes. Silence, a general instruction,
   an earlier approval or an inference from context is not consent for a new
   action.

Additional practical rules:

- Create physical backups in a folder outside the repository when a backup is
  requested for local work; never delete old backups.
- Cargo staging prefers the binary list from a project packaging manifest
  (`packaging/linux/nfpm.yaml`, `nfpm.yaml`), then the Cargo package matching
  the project name, then a project-name prefix; only when none match does it
  fall back to all built binaries. Never package unrelated workspace tools when
  a project-named or manifest-listed binary exists. When the project's own
  packaging script (`packaging/*/package.sh`) installs a different built binary
  under a manifest name - a small launcher instead of a second, nearly identical
  engine, for example - that mapping wins for the build and for the staged name.
- Cargo builds use the same manifest/Cargo package selection as staging; only
  the selected binaries are compiled. If that targeted build fails, fall back
  to the full workspace build.
- Package metadata (description, license, URL) is read from the project
  manifests (`Cargo.toml`, `pyproject.toml`, nfpm) and desktop files; Python
  `setup.cfg` (`[metadata] description`) and `setup.py` (`setup(description=...)`)
  supply only the description, never name, license or URL. CMake contributes the
  version, not these three fields. GPL/LGPL/AGPL texts are reported as `-only`
  unless the licence notice grants "any later version" before the licence terms
  start.
  `README*`, `LICENSE*`, `NOTICE*` and `THIRD-PARTY*` are staged. Never use the
  builder's own GPL license as a project fallback.
- `install.sh` writes the user-level entry as `git2pkg-local.desktop`
  ("git2pkg (local build)") and creates no entry at all when a packaged binary
  is present. A user-level file named `git2pkg.desktop` would shadow the packaged
  entry forever (XDG prefers `~/.local/share/applications`), so the launcher
  would keep starting a stale binary while the terminal runs the installed one.
  The same shadowing happens with a leftover export from a container tool
  (`Exec=/usr/bin/distrobox enter ...`); when a launcher starts an old build,
  check `~/.local/share/applications/git2pkg*.desktop` first.
- Arch packages use zstd level 20 (32 MiB window), which matches native
  `makepkg` output; level 19 produced packages about 4 % larger.
- Parser tests use recorded output of the real tool (`tar -tvf`, `dpkg-deb -c`,
  `rpm -qlp`, `pacman -F`), never a line written to match the code. The column
  layout of `tar` and `bsdtar` differs from what one would assume, and a
  fabricated sample only proves that the parser agrees with its author.
- Package content verification: every desktop entry in
  `usr/share/applications/*.desktop` must have its executable present in the
  package (all `Exec=` programs, not just one); start scripts below
  `/usr/share` count as valid. A package that fails this check is rejected, its
  strategy is marked incomplete, and it must never be recorded as a verified
  recipe.
- Native package payload and debug checks: a package whose only files are
  documentation, licences, man pages, desktop entries or application icons
  counts as empty and is rejected. Split debug packages are recognized by the
  package name (`<name>-debug`, `<name>-dbgsym`; `<name>-debug-tools` is a
  normal package), and Arch debug packages are only removed when their
  `.PKGINFO` carries `xdata = pkgtype=debug`.

---

## 5. Mandatory QA & Release Workflow

Before changes:

1. Clean unnecessary temporary files without touching Git data.
2. Create a safety backup tag, e.g.
   `git tag backup-before-<short-description>`.

After changes, all four gates must pass with zero warnings and zero errors:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

Then:

- Review `git diff` for rule 2 violations (hardcoded project names or repository
  URLs in Rust code).
- After a successful test round, empty the default output directory
  `~/Downloads/git2pkg/` (remove every test artifact, keep the directory) and
  remove the git2pkg caches `~/.cache/git2pkg/repos`, `objects` and `builds`.
  Never touch other applications' caches.
- Restart the GUI with the freshly built `target/release/git2pkg`.
- Commit locally with a clear message.

**Git authorization and release gate.** Nothing is pushed - no commit, tag or
release - without both:

1. a thorough test round: the four gates above plus the relevant end-to-end
   build/install/run checks for the changed path (the affected package formats
   and, for a release, the VM matrix). A quick `cargo test` alone is not a
   thorough test round; and
2. an explicit request from the maintainer. Even with a request, state what was
   tested and agree on the push before executing it.

The same gates run in CI (`.github/workflows/ci.yml`) on every push to `main`
and on every pull request.

**Hardcode guard.** `scripts/check-hardcode.sh` fails when `src/` or `tests/`
contain a concrete repository URL, a `git@host:owner/repo` remote or another
hosting URL; CI runs it next to the gates. `example.invalid`/`example.com` and
local endpoints stay allowed. For the judgement call a regular expression cannot
make - a product name or a branch keyed to one upstream project - the
`hardcode-guard` subagent reviews the diff and answers `VERDICT: PASS` or
`VERDICT: FAIL` with `file:line` references.

Version bumps happen **only when cutting a release**:

- Update `Cargo.toml` and `Cargo.lock` (via `cargo check`).
- Update `packaging/PKGBUILD` with an Arch-compliant `pkgver` without hyphens
  (for example `0.2.0alpha29`). This PKGBUILD builds the local checkout and
  deliberately has no `_tag` or source archive. It sets `options=('!lto')`
  because makepkg's default `-flto=auto` produces GCC LTO objects for the
  `ring` C code that `rust-lld` cannot link.
- Update `debian/changelog` and the fallback version in
  `packaging/git2pkg.spec`; both native recipes build the local checkout, and
  `packaging/build-rpm.sh` derives the RPM version from `Cargo.toml`.
- Create an annotated tag: `git tag -a v<VERSION> -m "Release v<VERSION>"`.
- Add curated release notes under `.github/release-notes/<tag>.md` with
  `Highlights` and `Changes`; the release workflow uses that file and falls
  back to a generated commit list when it is missing.
- Tags follow the authorization gate above; do not push them without an
  explicit maintainer request.

**Release policy.** Public GitHub Releases are for beta, rc and stable
milestones only. Alpha tags are internal snapshots: they may be pushed for
history, but the release workflow skips them, so no public Release is created.
Batch fixes instead of releasing each one. Deleting a Release entry does not
delete its Git tag.

**Version semantics.** A pre-release chain belongs to the next stable release:
`0.2.0-alpha.N` → `-beta.N` → `-rc.N` are all candidates for `0.2.0`, so
`0.2.0-rc.1` is never a candidate for a later major version. While the version
is `0.x`, the CLI, the package layout and the settings format may still change
without a major bump; `1.0.0` is a promise about interface and scope, not a
progress bar, and is set only when the deferred roadmap list is empty and the
VM matrix stands.

**Changelog scope.** The native recipes (`packaging/git2pkg.spec`,
`debian/changelog`) carry the published milestones only: beta, rc and stable.
Alpha tags are internal snapshots and get no changelog entry, so both files stay
short and agree with the release page.

Documentation-only commits do **not** require a version bump or release tag.

---

## 6. Current Milestone & Roadmap (as of `v0.2.0-beta.38`)

Current release: `v0.2.0-beta.38`.

Completed through `beta.37`: see Git history and the published changelogs; the
durable behavior is documented in section 1.

Current focus: build/CMake hardening and cross-distribution release testing.

**Release criterion:** the VM matrix (Mint 22.3, Ubuntu 26.10, Fedora 45,
openSUSE Tumbleweed; all with Podman) must stand.

**Deferred (see rule 6; do not implement during beta/rc):** support source
archives (`.tar.gz`, `.tar.xz`, `.zip`) and local source directories in addition
to Git URLs. Read version and metadata from project manifests; do not assume Git
tags, submodules or LFS. CLI first, GUI path picker later. No project names or
special cases in code.

**Deferred UX:** copy the CLI log into the output directory before the workspace
is removed. Saved logs already name the repository and the attempt.

- **`v0.2.0-rc.1` → `v0.2.0`**: release candidate, then the first stable
  release. `0.2.0` means "the first release that is usable"; the whole
  `alpha.N` → `beta.N` → `rc.N` chain belongs to it.
- **`v0.3.0`**: the deferred scope - source archives and local source
  directories in addition to Git URLs (CLI first).
- **`v0.4.0`**: the deferred UX work and whatever else is still open.
- **`v1.0.0`**: only when the deferred list is empty and the VM matrix stands.

When updating this roadmap, keep the current version at the top accurate.
