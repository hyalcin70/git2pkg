<p align="center"><img src="assets/app_icon.png" alt="git2pkg" width="128"></p>

[English](README.md) | [Deutsch](README.de.md) | [Türkçe](README.tr.md) | [Español](README.es.md) | [Français](README.fr.md)

# git2pkg

[![CI](https://github.com/hyalcin70/git2pkg/actions/workflows/ci.yml/badge.svg)](https://github.com/hyalcin70/git2pkg/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/hyalcin70/git2pkg?include_prereleases&label=release)](https://github.com/hyalcin70/git2pkg/releases)

A small Linux desktop GUI that builds **supported native Linux projects** from
Git repositories **inside a disposable Podman/Docker container** and drops the
finished artifact into a visible output folder (`~/Downloads/git2pkg` by
default). The host never needs a compiler toolchain or build libraries.

`git2pkg` works entirely locally, follows fixed rules and every step can be traced. **It contains no AI,
no LLM and no external API calls.** Build decisions come from file detection,
regular expressions over compiler output, and the container's package manager.

> [!WARNING]
> **Beta status:** `git2pkg` is in beta: the supported scope is complete and the focus is stability. Please test with disposable containers, keep backups, and report failures with the complete build log.

## Screenshots

<p align="center">
  <img src="assets/screenshots/working-build-dark.png" alt="A running build: live container log, detected build system and compilation" width="49%">
  <img src="assets/screenshots/finished-package-light.png" alt="A finished package with its output path and the native install command" width="49%">
</p>
<p align="center">
  <img src="assets/screenshots/multi-distro-target.png" alt="Choosing a different target release" width="49%">
  <img src="assets/screenshots/info-dialog.png" alt="The info dialog with version, license and the number of learned rules" width="49%">
</p>

## Supported scope

`git2pkg` is built for native Linux desktop and CLI projects. It is **not a
universal builder**: the supported build systems, target formats and host
distributions are listed below. Anything outside this matrix may work, but it is
not part of the tested support scope.

| Area | Supported |
|---|---|
| Host | x86_64 Linux with Podman or Docker |
| Targets | Arch/CachyOS `.pkg.tar.zst`, Debian/Ubuntu/Mint `.deb`, Fedora/RHEL and openSUSE `.rpm`, standalone binary |
| Tested releases | Debian 13, Ubuntu 24.04/26.04/26.10 (Linux Mint 22.x), Fedora 44/45, openSUSE Tumbleweed and Leap 16.x |
| Build systems | CMake, Meson, Autotools, Cargo, Go, Python, Make, qmake |
| Dependency lookup | Distribution packages inside the target container, verified after installation |
| Not supported | Embedded/microcontroller toolchains, mobile apps, web apps, IDE plugins, kernel modules, cross-architecture builds, proprietary SDKs that cannot be installed in the container, guaranteed compliance with distribution packaging policies |

> **ⓘ Information**
>
> **« Public source code alone does not imply Linux support. »**
>
> But: git2pkg supports projects that officially target Linux. What matters is
> the project's own support statement, not the availability of its source code.
>
> <details>
> <summary>Detail: What is in the support matrix?</summary>
>
> - ✓ **Official Linux-target projects** (supported by git2pkg).
> - ✗ **Windows/macOS-only projects** and **community-only ports** are outside
>   the support matrix.
>
> </details>

`git2pkg` is not a replacement for distribution packaging, AUR, Flatpak or a
security audit. It builds what it can build reliably, reports the rest clearly,
and the resulting package should be tested on the target distribution.

## Why I Built This

I love discovering new open-source tools on GitHub, GitLab and elsewhere, but I
did not want to clutter my main system with dozens of build libraries and
development headers — or depend blindly on third-party repositories such as the
AUR. So I built `git2pkg`: the build runs in a temporary throwaway container,
the host stays completely clean, and what comes out at the end is a native
package (`.pkg.tar.zst`, `.deb`, `.rpm`) or a single binary — usable through a
simple GUI.

## Features

- Paste a Git repository URL, pick a target format, click **Start build**.
- **Build options before the build:** git2pkg reads Cargo features and
  CMake/Meson options from the project manifests and shows them in a popup.
  Defaults stay selected; only values you change are passed to the build. A
  Refresh action updates the cached clone and keeps choices for options that
  still exist.
- **Preflight:** `--preflight` in the CLI or **Check requirements** in the GUI
  compares declared CMake, Meson, Rust, Python and Node minimums with the
  target image. Exit code 3 means a declared requirement is not satisfied.
- **Explicit build options:** `--define=KEY=VALUE` for CMake/Meson,
  `--feature=NAME` for Cargo and `--without-frontend` for Python projects.
- **Source integrity (opt-in):** the clone is refreshed fail-closed, checked
  with `git fsck` and a clean working tree, and the build tree must match the
  verified commit. `--require-signature` refuses unsigned tags/commits;
  `--isolated-source` builds from a `git archive` without `.git`, hooks or
  local Git configuration. Both are also checkboxes in the GUI.
- **Automatic theme**: follows the desktop light/dark setting at startup (via
  the `dark-light` crate); falls back to light when it cannot be detected. An
  **Auto / Light / Dark** button in the top-right corner overrides it.
- **Automatic language**: German (`de*`), Turkish (`tr*`), Spanish (`es*`) or
  French (`fr*`) from `LC_ALL`, `LC_MESSAGES` or `LANG`; English everywhere
  else. An **EN / DE / TR / ES / FR** dropdown switches languages at any time.
- **Embedded Noto Sans / Noto Sans Mono fonts** guarantee correct rendering of
  Turkish characters (İ, ı, ğ, Ğ, ş, Ş) and all Spanish/French accents.
- Automatic host detection from `/etc/os-release` (Arch/CachyOS, Ubuntu/Debian,
  Fedora, openSUSE) with matching install commands (`pacman -U`, `apt install`,
  `dnf install`, `zypper install`).
- Automatic build-system detection (`Cargo.toml`, `CMakeLists.txt`, `meson.build`,
  Autotools (`configure.ac`), qmake (`.pro`), `go.mod`, `pyproject.toml`,
  `Makefile`).
- Repository build scripts are selected by target distribution; scripts for
  other distributions or operating systems are ignored.
- Live, scrollable build log streamed from the container, with a copy button.
- Retrying with another strategy reuses the existing build workspace (no second
  clone) and automatically saves the previous failed log.
- Missing-dependency resolution: the compiler output is scanned for missing
  headers, pkg-config packages, CMake modules, tools and linker libraries; the
  matching package is installed **inside the throwaway container** and then
  verified (the header/module/library must really exist) before the build is
  retried (max. 5 attempts). Only verified matches are remembered.
- Failure diagnosis: builds are classified (missing dependency, version/ABI
  mismatch, bundled code, compiler error, packaging error). Fatal ABI or
  bundled-finder conflicts stop the build immediately with a clear version/ABI
  diagnosis instead of trying random packages.
- Native packages: `.pkg.tar.zst` (Arch; assembled directly, in-tree `PKGBUILD`
  via `makepkg` when present), `.deb` (Debian/Ubuntu, via `dpkg-deb`), `.rpm`
  (Fedora/openSUSE, via `rpmbuild`). Projects that ship their own `debian/` or
  `*.spec` are packaged with `dpkg-buildpackage`/`rpmbuild` using that recipe.
  A release can be chosen explicitly (`--target=debian:13`,
  `--target=ubuntu:24.04`, `--target=fedora:45`), so a package built on one
  distribution matches the target release - the GUI offers the same choice as
  "Target release". The release field is editable: its presets name the official
  image plus the derivatives it serves (Mint, Pop!_OS, CachyOS, Manjaro,
  AlmaLinux, Rocky, Slowroll), and any valid image tag can be typed. Package
  filenames include the target image, for example
  `name_1.0_amd64-ubuntu-24.04.deb`, so different releases do not overwrite
  each other.
- Optional prebuilt builder images (`packaging/builders/build.sh`) carry the
  complete toolchain for each distribution and make repeated builds several
  times faster; without them everything works as before.
- **Output folder**: finished artifacts land in `~/Downloads/git2pkg` by default.
  Change it in the GUI with the native folder picker (`rfd`) or type a path.
- Result actions: open the output folder, save the build recipe, and see the
  exact install command before anything is executed. Installing from the GUI
  refreshes the package index first (`pacman -Sy`, `apt-get update`,
  `dnf --refresh`, `zypper refresh`), so stale mirrors do not break the
  dependency download; a remaining mirror error is reported with a hint.
- Optional headless mode: `git2pkg --cli <url> [options]`. The GUI always
  builds the repository's default branch; `--ref` is available in the headless
  CLI only. `--release` drops the Git snapshot suffix from the package version
  (`2.2.4.g14e6df0` becomes `2.2.4`); a trailing development marker such as
  `devel` is removed as well (`2.1.5devel` becomes `2.1.5`). The GUI offers the
  same switch as the checkbox "Package version without Git hash".
- Explicit build options in the CLI: `--define=KEY=VALUE` (repeatable) for
  CMake/Meson, `--feature=NAME` (repeatable) for Cargo and
  `--without-frontend` for Python projects. `--require-signature` requires a
  valid Git signature, `--isolated-source` builds from a `git archive` without
  `.git`. `--preflight` checks the declared
  minimum versions and exits with 0 (satisfied), 3 (requirement not satisfied)
  or 2 (preflight failed).
- Multi-track projects: the scanner logs the primary build system and the side tracks it found
  (`[profile] primary=python, side_tracks=[web-frontend:pnpm]`). A web frontend in `src-ui/` or
  `frontend/` is built with npm, pnpm or yarn, and its compiled assets are shipped in the package
  (`<python-package>/static/frontend/` or `usr/share/<package>/frontend/`). The
  production build is preferred, source maps are dropped and only the primary
  web-app package receives the assets.
- The GUI always starts with the detected host target; a release or format from
  an earlier session is not restored. A failed `cargo build` whose own error
  names `--features …` is retried once with exactly those flags.
- How it works, step by step: [`docs/how-it-works.md`](docs/how-it-works.md).
- Security policy and how to report a vulnerability: [`SECURITY.md`](SECURITY.md).
- Maintainer support is available in German, Turkish and English; the documentation is also translated into German, Turkish, Spanish and French, but support in other languages may be limited.
- Reset learned mappings with `git2pkg --reset-learning` (the Git repository cache is kept).
- Inspect learned dependency mappings with `git2pkg --explain-learning`.
- Stages the project's own `.desktop`, icon, man-page and standardized `packaging/` files (udev, polkit, systemd, sysusers, modprobe); systemd units whose `Exec` path is missing are skipped.

## Requirements

- Rust 1.89+ (for building from source)
- Podman (preferred) or Docker
- A graphical session (Wayland or X11) for the GUI

## Build from source

```sh
# once: current Rust toolchain (the distro version is often too old)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"

git clone https://github.com/hyalcin70/git2pkg.git
cd git2pkg
rustup default stable
cargo build --release
```

`git2pkg` needs Rust 1.89 or newer. Linux Mint 22.3 (Ubuntu 24.04) ships 1.75,
Debian 13 ships 1.85 - `rustup default stable` provides a toolchain that is new
enough.

Run the GUI with `cargo run --release`, or the CLI with
`cargo run --release -- --cli https://github.com/user/repo`.

## Desktop installation

From the repository root, run `./install.sh`. It builds the release binary and
then asks **where** to put it: the project folder (default), `~/Applications`,
the Desktop, or a custom path. A start-menu entry is offered afterwards.
Use `./uninstall.sh` to remove the binary and the menu entry again — it reads
the installed path from the `.desktop` file. The user-level entry is named
`git2pkg (local build)`: if git2pkg is already installed from a package, the
script keeps the packaged entry in charge and creates no second one, so the
launcher always starts the installed version.

## Native packages

Build `git2pkg` itself as a regular system package for your distribution. All
recipes build the current checkout and require Rust 1.89 or newer.

### Arch / CachyOS

```sh
cd packaging
makepkg -sc      # build the package and remove src/ and pkg/
# makepkg -sic   # same, then install it
```

### Debian / Ubuntu

```sh
sudo apt install debhelper dpkg-dev build-essential cargo rustc pkg-config \
  libxkbcommon-dev libwayland-dev libxcb1-dev libxrandr-dev libxi-dev \
  libxcursor-dev libx11-dev libgl1-mesa-dev libatk1.0-dev libgtk-3-dev \
  libasound2-dev
dpkg-buildpackage -us -uc -b
sudo apt install ../git2pkg_*.deb
```

If the distribution's Rust is older than 1.89, install the current stable
toolchain with `rustup` first.

### Fedora / RHEL

```sh
sudo dnf install rpm-build rpmdevtools cargo rust pkgconf-pkg-config dnf-plugins-core
sudo dnf builddep packaging/git2pkg.spec
./packaging/build-rpm.sh
sudo dnf install ~/rpmbuild/RPMS/*/git2pkg-*.rpm
```

### openSUSE

```sh
sudo zypper install rpm-build cargo rust pkgconf-pkg-config \
  libxkbcommon-devel wayland-devel libxcb-devel libXrandr-devel \
  libXi-devel libXcursor-devel Mesa-libGL-devel atk-devel gtk3-devel alsa-devel
./packaging/build-rpm.sh
sudo zypper install ~/rpmbuild/RPMS/*/git2pkg-*.rpm
```

## Project layout

```
src/
  main.rs            entry point, GUI vs. CLI dispatch
  cli.rs             headless mode
  core/              pure logic, no UI code
    distro.rs        /etc/os-release parsing
    detector.rs      build-system detection
    resolver.rs      regex error analysis + search commands
    container.rs     container orchestration and packaging
    packaging/       Arch/Debian/RPM packaging backends
  gui/
    app.rs           eframe/egui application
    fonts.rs         embedded Noto fonts
    i18n.rs          EN/DE/TR/ES/FR texts, locale and theme detection
    settings.rs      GUI settings (output folder, theme)
assets/              fonts, icon, dependency knowledge base
scripts/             manual smoke corpus (repository URLs as arguments)
packaging/           Arch PKGBUILD, RPM spec/build script and desktop entry
debian/              Debian/Ubuntu packaging (dpkg-buildpackage)
.github/workflows/   CI and tag-driven release workflows
.gitlab-ci.yml       GitLab CI build and package job
```

## CI / Releases

Pushing a tag matching `v*` triggers `.github/workflows/release.yml`. The job
builds the Linux `x86_64` binary on `ubuntu-24.04`, produces
`git2pkg-linux-x86_64.tar.gz` plus a `.sha256` file and attaches both to the
GitHub release. Alpha tags are internal snapshots and are skipped; beta,
release-candidate and stable tags are published (beta/RC as pre-releases).
`.gitlab-ci.yml` builds the same tarball on GitLab and exposes it as a job
artifact.

## Contributing & Translations

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for the
pull-request workflow, the `cargo fmt` / `cargo clippy` requirements, and for
adding new build systems.

### Adding a language

Every user-facing string lives in `src/gui/i18n.rs`:

1. Add a `Language` variant and include it in `Language::ALL` — this array
   drives the dropdown in the toolbar.
2. Extend `Language::detect()` with the locale prefix (`de`, `tr`, `es`, `fr`,
   ...) and add its short code and label.
3. Add the new translation to **every** `Texts::get(...)` call. The argument
   order is `EN, DE, TR, ES, FR, <new language>` and must stay identical
   everywhere.
4. Verify that the bundled fonts in `assets/` really contain the glyphs of the
   new language.
5. Run `cargo fmt`, `cargo clippy` and `cargo test` before opening the PR.

### Reporting a failed build

Click **Save log** in the GUI to write
`git2pkg-build-<repository>-<attempt>.log` into the folder you choose. A
failed CLI build keeps `git2pkg-build-<repository>-1.log` in the build
workspace under `~/.cache/git2pkg/builds/`. Open a new issue using the
**Build failure** template and paste the **complete** log, the Git repository
URL, the **target release** (for example `debian:13` or `fedora:45`), your
host distribution and whether you use Podman or Docker.
Say briefly what the project is and that it is a native Linux application:
web and Electron apps are outside the supported scope. A screenshot of only
the last line is usually not enough to identify a missing dependency.

## Support

Support is entirely voluntary. If `git2pkg` saves you time, star the repository,
share it with someone who builds from source, report a bug with the saved log,
or contribute a translation. There is no telemetry and no obligation — the tool
works exactly the same whether you do any of this or not.

> [!IMPORTANT]
> **Project Scope & Solo Maintenance:** `git2pkg` is an independent solo hobby project maintained in my spare time. There is no support promise and no guaranteed response time. Starting from the Beta stage, best-effort support focuses strictly on the supported mainstream distribution families (**Arch / CachyOS**, **Debian / Ubuntu / Linux Mint**, **Fedora / Red Hat**, and **openSUSE**). Other distributions may work, but they are outside the tested support matrix.

## Credits & Transparency

I came up with the idea for this project, steered its direction, tested it, and analyzed bugs — while almost the entire source code was written with the help of AI tools. I want to state that openly and honestly.

## License

GPL-3.0-or-later — see [LICENSE](LICENSE). The bundled Noto Sans and Noto Sans
Mono font files in `assets/` are licensed under the SIL Open Font License 1.1.

## Acknowledgments

<a href="https://opencode.ai"><img src="assets/badges/opencode-deepseek.svg" alt="OpenCode with DeepSeek V4.1 Flash 1017" height="28"></a>

`git2pkg` was written with help from the AI tool [OpenCode](https://opencode.ai) and the model **DeepSeek V4.1 Flash 1017**. It ran locally on the developer's computer and helped write the code and the tests.

The finished program contains no AI: `git2pkg` works with fixed rules and always gives the same result for the same input.
