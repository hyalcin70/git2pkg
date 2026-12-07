Languages: **English** · [German](how-it-works.de.md) · [Turkish](how-it-works.tr.md) · [Spanish](how-it-works.es.md) · [French](how-it-works.fr.md)

# How git2pkg works

`git2pkg` builds a native Linux package (`.pkg.tar.zst`, `.deb`, `.rpm`) or a
single program from a public Git repository. The whole build runs in a
throwaway container, so the host needs neither a compiler nor build libraries.
Every decision follows fixed rules: file detection, regular expressions over
compiler output, and the package manager inside the container. There is no AI,
no LLM call and no external service.

Supported inputs are native Linux desktop and CLI projects using CMake, Meson,
Autotools, Cargo, Go, Python, Make or qmake. Embedded/microcontroller
toolchains, IDE plugins, mobile apps and web apps are out of scope. A public
repository alone does not imply Linux support: the project's own support
statement decides.

## The build at a glance

1. **Fetch the source.** The repository is cloned into a durable cache
   (`~/.cache/git2pkg/repos/repo-<hash>`) and refreshed there. The update is
   fail-closed: a failed fetch, reset or clean aborts the build; `git fsck` and
   a clean `git status` are required, and the workspace must resolve to the
   verified commit. A requested ref is verified against the commit fetched for
   it. With `--require-signature` Git must verify the tag or commit with a key
   in your GPG keyring. With `--isolated-source` the verified commit is
   extracted with `git archive`, so the tree carries no `.git`, hooks or local
   Git configuration; projects that call `git describe` during their build need
   the normal mode. The package version is resolved from the verified cache
   before extraction, so an isolated build keeps the tag-derived version. The
   build itself works on an independent copy under `builds/build-<id>/src`.
2. **Take a profile.** A scanner records the primary track (build system) and
   the side tracks next to it, such as a web frontend in `src-ui/` or
   `frontend/`, a documentation generator, systemd units or shell completions.
   The result is logged: `[profile] primary=python,
   side_tracks=[web-frontend:pnpm]`.
3. **Start the container.** Podman (preferred) or Docker runs an image of the
   target distribution, for example `debian:13`, `fedora:45` or
   `opensuse/tumbleweed`. The image is discarded afterwards.
4. **Prepare.** The project is copied in, the tools of the build system are
   installed, and previously learned packages are pre-installed.
5. **Build.** The generated step configures and compiles. If it fails, healing
   starts.
6. **Stage.** The project's install rules write into a staging directory; when
   there are none, built programs and libraries are placed generically.
7. **Package.** The staging tree becomes the target format, with metadata and
   runtime dependencies.
8. **Verify.** Content and startability are checked - a package with a desktop
   entry must contain the program that entry names.
9. **Clean up.** Work copy and build cache are removed; the source cache stays
   unless it is deleted explicitly.

## Primary and side tracks

`git2pkg` does not stop at the first build system it finds. It logs a primary
track plus every side track:

- **web-frontend**: `src-ui/` or `frontend/` with a `package.json`; the package
  manager comes from `pnpm-lock.yaml`, `yarn.lock` or the `packageManager`
  field.
- **docs**: Sphinx (`docs/conf.py`), MkDocs (`mkdocs.yml`) or Docusaurus.
- **systemd-units** and **shell-completions** from the standardized
  `packaging/` directories.

Learned recipes are stored under the combined key (for example
`tracks:python+web-frontend:pnpm:arch`) and under the plain primary track. A
new project with the same composition inherits the experience directly; a
project with other side tracks falls back to the primary.

## Build options and preflight

After the URL is submitted, the GUI reads the project manifests and opens a
build-options popup before the build starts:

- **Cargo features** from `[features]` in `Cargo.toml`.
- **CMake options** from `option(...)` in `CMakeLists.txt`.
- **Meson options** from `meson.options` or `meson_options.txt` (boolean,
  combo and string options).

The project defaults stay selected. Only values that differ from the default
are passed on: Cargo receives `--features` (and `--no-default-features` when a
default feature was unchecked), CMake and Meson receive `-DKEY=VALUE`.
Cargo-only projects show only their feature checkboxes. Python projects with
`src-ui/package.json` or `frontend/package.json` get a direct
"Skip the Python frontend" switch. The manual CMake/Meson fallback is hidden
behind a link and is only shown when the project can consume defines.

The popup opens from the cached clone. **Refresh** updates the clone only when
requested, rereads the manifests and keeps choices for options that still
exist. The target image is never changed and no extra repository is mixed in.

**Preflight** (`--preflight`, or "Check requirements" in the GUI) reads the
declared minimum versions from CMake, Meson, Cargo, `pyproject.toml` and a
frontend `package.json`, then probes the target container. It reports each
requirement with its source file and exits with:

```text
0  all declared requirements are satisfied
3  a declared requirement is not satisfied
2  the preflight itself failed
```

The report is advisory. A too-old Rust toolchain may still be healed through
Rustup during the build; the preflight reports the baseline toolchain of the
target image, not the post-healing state.

## Dependency resolution

Missing headers, pkg-config modules, CMake modules, tools and linker libraries
are read from the compiler output. `git2pkg` looks for the matching
distribution package inside the container, installs it and then verifies that
the missing artifact really exists:

- A package is learned only when it actually provides the artifact (header,
  module, program, library, CMake configuration).
- A package that merely pulls the provider does not count as the fix; the real
  owner is determined.
- Candidates that do not exist or keep failing are cached negatively and
  blocked after two strikes.
- Python dependencies (`[project].dependencies`) are mapped to distribution
  packages through a table and a naming convention; before the metadata is
  written, the configured repositories are asked whether they ship them.
  Unavailable entries are dropped and logged, never written as a hard
  dependency.

Python projects are built once as a wheel, and that wheel is installed - no
second source build. A web frontend is built beforehand with npm, pnpm or yarn
in production mode, source maps are discarded, and the assets land in the
primary Python web-app package under `static/frontend/` (or
`usr/share/<package>/frontend/`). A top-level `conftest.py` in the package
directory is removed so two packages cannot collide.

## Self-healing

When a build fails on an error no package can fix, `git2pkg` tries generic
hypotheses - inside the container only, never guessed:

- **Declarative rules** from `assets/healing_rules.json`: legacy C flags
  (`-std=gnu17 -fcommon` plus relaxed diagnostics), legacy C++ flags,
  `autoreconf -fi`, the CMake policy minimum, or a single job for parallel
  races.
- **Structure knowledge**: verified package and flag combinations per technical
  signature (family, build system, traits, modules), reused by projects with
  the same structure.
- **Recipes**: a successful strategy with its package list, exact for the
  repository and generic for signature and track composition.
- **Cargo features**: when the error itself names
  `cargo build --features sqlite` (or `--all-features`), the build is retried
  once with exactly those flags and remembers them in the recipe. A normal
  `cargo build --release` stays unchanged.
- **Outdated Cargo**: a distribution Cargo too old for `edition2024` is treated
  as a toolchain problem and retried with current stable Rust through Rustup.
  Cargo projects install `cargo`/`rustc` up front.
- **Stale SUSE metadata**: the base setup refreshes zypper metadata and asks
  for the `pkg-config` capability, which Leap 15.6 and newer releases provide.

A hypothesis that carries the build past its error is abstracted - paths,
numbers and quoted names become placeholders - and stored as a verified rule.
A later project with the same error class uses it immediately.

### Schemas and migration

Recipes carry a `recipe_schema_version`, the whole learning store a
`schema_version`. When `git2pkg` is updated and the version changes, loading
migrates the store automatically:

```text
[learn] migrated learned state to schema v8 (kept 3 verified rules,
cleared stale recipes/failures)
```

Verified tool-to-package rules and verified healing rules stay. Build recipes,
stored "strategy failed" markers, the negative cache and unverified or
obviously invalid entries are dropped. A manual reset after an update is not
needed.

## Packaging

- **Arch/CachyOS**: `.pkg.tar.zst`, assembled directly from
  `.PKGINFO`/`.MTREE`; an existing `PKGBUILD` is used through `makepkg`.
- **Debian/Ubuntu/Mint**: `.deb` through `dpkg-deb`, dependencies through
  `dpkg-shlibdeps`; a project-owned `debian/` is used with
  `dpkg-buildpackage`.
- **Fedora/RHEL and openSUSE**: `.rpm` through `rpmbuild`; a project-owned
  `*.spec` is preferred.
- **Standalone**: the built program as a single file.

Package filenames include the target image, for example
`name_1.0_amd64-ubuntu-24.04.deb`,
`name-1.0-1.x86_64-fedora-45.rpm` or
`name-1.0-1-x86_64-opensuse-leap-16.1.pkg.tar.zst`, so artifacts for different
releases do not overwrite each other.

Metadata (name, version, description, license, URL) comes from the project's
manifests or Git tags. When `HEAD` is not exactly on a tag, the version gets a
snapshot suffix (`.r<count>.g<hash>`). The option "Package version without Git
hash" (CLI: `--release`, GUI: checkbox, on by default) removes that suffix and a
trailing development marker.

Runtime dependencies are determined, not guessed: directly linked libraries,
the icon theme for `hicolor` icons, the Python interpreter for Python packages,
and libraries loaded through `dlopen` (as a recommendation only). Python
packages are checked against the repositories before the metadata is written.

## Learning and sharing

The learning store lives in `~/.config/git2pkg/learned_mappings.json` and holds
verified dependency rules, healing rules, structure blocks, recipes and the
negative cache. It grows with every run and is safe against concurrent writers
(GUI and CLI); a damaged file is preserved instead of being overwritten.

The generic rules can be shared through the GUI or the CLI:

```bash
git2pkg --export-learning rules.json
git2pkg --import-learning rules.json
```

The export contains only generic knowledge - package table, verified healing
rules, structure blocks - without repository hashes, URLs or paths. The import
validates every entry and rejects URLs, shell syntax and unknown commands.

## Caches and locations

- `~/.cache/git2pkg/repos/repo-<hash>`: durable source clones, refreshed on
  every run and cleaned after 14 days without use or above 2 GB / 20 entries.
- `~/.cache/git2pkg/builds/build-<id>`: temporary work copies; orphaned
  directories older than 24 hours are removed.
- `~/.config/git2pkg/learned_mappings.json`: the learning store, never touched
  by cache cleanup.
- Output: `~/Downloads/git2pkg` by default, configurable.

After a successful build the GUI asks whether the source cache of that
repository should be kept or deleted; the size is shown.

## The graphical interface

- **Top bar**: engine (Auto/Podman/Docker), language (EN/DE/TR/ES/FR), theme and
  an info dialog.
- **Form**: repository URL, target format, target release (free text with
  presets for Debian, Ubuntu, Fedora, AlmaLinux/Rocky, openSUSE
  Leap/Tumbleweed and Arch), output folder, the "Package version without Git
  hash" option. The top bar has a "Tools" menu with the learned-rule count and
  export, import and reset.
  **Check requirements** runs the preflight. **Start build** opens the build
  options popup before the build starts.
- **Build view**: live log with colored lines, step display and rounds.
- **Success dialog**: install the package (with an automatic index refresh and
  a readable hint for mirror problems), open the output folder or just close.
- **Failure dialog**: try the next strategy or delete the repository cache
  directly.
- **Start**: target format and release are session state - the window always
  opens with the detected host distribution.

## Command line

```text
git2pkg --cli <URL> [--format=package|binary] [--target=auto|arch|debian|
        fedora|opensuse] [--target=<family>:<tag>] [--ref=<tag|branch|commit>]
        [--release] [--define=KEY=VALUE] [--feature=NAME]
        [--without-frontend] [--require-signature] [--isolated-source]
        [--preflight]
git2pkg --explain-learning
git2pkg --reset-learning
git2pkg --export-learning <file.json>
git2pkg --import-learning <file.json>
```

The headless mode writes the complete run to a log
(`git2pkg-build-<repo>-<n>.log`) and exits with a status code. Build logs are
English on purpose, so a failure report is readable regardless of the desktop
language.

## Determinism, limits and privacy

- No AI, no LLM calls, no external APIs. Same input, same rules.
- Network access only where a build needs it: the Git clone, the distribution
  repositories inside the container and - only for packages explicitly marked
  as `vendor` - PyPI.
- The container is disposable; the host system is not modified.
- Limits: no embedded, mobile, IDE or web-app projects, no cross-architecture
  builds. Anything outside the support matrix may work but is not part of the
  tested scope.

## In short

`git2pkg` takes a Git repository, detects its build style and side tracks,
builds it in isolation for the target distribution, resolves missing
dependencies with proof, heals typical build errors with proven rules and
delivers an installable package. What it learns stays local, is traceable and
can be shared.
