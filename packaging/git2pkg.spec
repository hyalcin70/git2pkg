%global debug_package %{nil}

Name:           git2pkg
Version:        %{?git2pkg_version}%{!?git2pkg_version:0.2.0~beta.2}
Release:        1%{?dist}
Summary:        Isolated package builder from Git repositories
License:        GPL-3.0-or-later
URL:            https://github.com/hyalcin70/git2pkg
Source0:        %{name}-%{version}.tar.gz

BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  pkgconfig(alsa)
BuildRequires:  pkgconfig(atk)
BuildRequires:  pkgconfig(gl)
BuildRequires:  pkgconfig(gtk+-3.0)
BuildRequires:  pkgconfig(wayland-client)
BuildRequires:  pkgconfig(x11)
BuildRequires:  pkgconfig(xcb)
BuildRequires:  pkgconfig(xcursor)
BuildRequires:  pkgconfig(xi)
BuildRequires:  pkgconfig(xkbcommon)
BuildRequires:  pkgconfig(xrandr)

%description
git2pkg builds a Git repository inside a disposable Podman or Docker
container and produces a native package or a standalone binary. The host
system does not need a compiler toolchain or build libraries.

%prep
%autosetup -n %{name}-%{version}

%build
cargo build --release --locked

%install
install -Dm755 target/release/git2pkg %{buildroot}%{_bindir}/git2pkg
install -Dm644 packaging/git2pkg.desktop %{buildroot}%{_datadir}/applications/git2pkg.desktop
install -Dm644 assets/app_icon.png %{buildroot}%{_datadir}/icons/hicolor/256x256/apps/git2pkg.png
install -Dm644 assets/app_icon.png %{buildroot}%{_datadir}/pixmaps/git2pkg.png

%files
%{_bindir}/git2pkg
%{_datadir}/applications/git2pkg.desktop
%{_datadir}/icons/hicolor/256x256/apps/git2pkg.png
%{_datadir}/pixmaps/git2pkg.png
%doc README.md
%license LICENSE

%changelog
* Tue Dec 01 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.2-1
- Stage man pages and standardized packaging/ system files.
- Skip systemd units whose Exec path is not packaged or provided.

* Tue Dec 01 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.1-1
- First beta: release tarball built on Ubuntu 24.04 (glibc 2.39).
- VM matrix: Mint 22.3, Ubuntu 26.10, Fedora 45, openSUSE Tumbleweed.
- AGENTS.md restructured for agent readability.

* Tue Dec 01 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.55-1
- Vendor Python distributions that a target distribution does not package.
- Declare their native companions (sounddevice -> portaudio).

* Tue Dec 01 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.54-1
- Relocate Debian/Ubuntu Python installs from usr/local to dist-packages.
- Fix RPM file lists with spaces, RECORD and Fedora bytecode brp.

* Tue Dec 01 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.53-1
- Map Python runtime requirements to distribution packages.
- Take the package name from pyproject.toml.

* Tue Dec 01 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.52-1
- Recognise Autoconf's missing-library message (ncurses on clean Ubuntu).
- Cancel the CLI on Ctrl-C and remove the build container.
- Rank and limit generic package-search candidates.
- Do not penalise a mapping when the container stops answering.

* Tue Dec 01 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.51-1
- Add data-driven build-only stubs for libraries a distribution removed.
- Keep stubs outside the package and out of learned dependencies.

* Tue Dec 01 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.50-1
- Fix generic package search on Debian/Ubuntu (apt output format).
- Fix Python shebang rewrite and interpreter dependency.
- Do not recommend a library the package itself ships.
- Harden CLI exit codes, ref error messages and GUI target handling.
- Clean stale staging trees between strategy attempts.

* Mon Nov 30 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.49-1
- Rewrite Python script shebangs to /usr/bin/env python3.
- Add the Python interpreter as a runtime dependency (python/python3).
- Validate a Python CLI package end to end.

* Mon Nov 30 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.48-1
- Try every candidate from the generic package search until one verifies.
- Verify CMake modules backed by programs via command -v (clang-tidy).
- Detect "requested but executable not found" inside CMake error blocks.
- Add curated names for httplib and clang-tidy.

* Mon Nov 30 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.47-1
- Run the CMake/Meson binary fallback only when no files were staged.
- Keep headers and static libraries of library installs intact.
- Avoid staging examples/tests as the package program.

* Mon Nov 30 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.46-1
- Ignore harness error markers in file lookups (fixes false ECM evidence).
- Never force DirectStagingFallback from a recipe for projects with deps/.
- Stage the Debian tree before dpkg-shlibdeps and parse only shlibs lines.
- Document that the GUI builds the default branch; --ref is CLI-only.

* Mon Nov 30 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.45-1
- Build a specific Git tag, branch or commit with --ref/--tag.
- Checkout the ref in the workspace and update submodules.
- Keep an exact tag version; branches and commits get a snapshot suffix.
- Compress Arch packages with zstd level 20, matching native makepkg.

* Mon Nov 30 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.44-1
- Scope CMake config mode to the affected module (_DIR only).
- Fix Freetype::Freetype when the superbuild config defines lower-case targets.
- Keep ldd/readelf warnings from aborting under pipefail.
- Deduplicate Debian optional dependencies and skip -dev/-devel candidates.

* Sun Nov 29 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.43-1
- Replace @DATE@ in AppStream data and warn about leftover placeholders.
- Mark untagged builds with a commit suffix instead of claiming the release.
- Keep an in-tree Debian/RPM recipe's own version authoritative.
- Accept exact file-database hits (gstreamer-1.0 -> libgstreamer1.0-dev).

* Sun Nov 29 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.42-1
- Heal "DSO missing from command line" with the named library.
- Never turn a linker error into a package guess from a stale cache.
- Prefer superbuild CMake configs over system packages.
- Stage AppStream/MIME data and use measured icon sizes.
- Suggest dlopen libraries only as optional dependencies.
- Retry a stale Arch package index; fix the empty apt-file cache.
- Print the last real build error; restart a dead container.

* Sun Nov 29 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.41-1
- Reuse a project's built dependencies between runs (cache).
- Read declared dependencies from build scripts, CI and nested CMakeLists.
- Translate library names into the distribution's package name.
- Recognise and heal out-of-memory kills; keep compiled objects.
- Parse real tar/dpkg-deb output for package verification.
- Install a finished package from the GUI through pkexec.

* Sat Nov 28 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.40-1
- Prerelease versions sort below the final release in Debian, RPM and Arch.
- A chosen target image decides the package family.
- install.sh no longer shadows a packaged start-menu entry.
- Credits: OpenCode with DeepSeek V4.1 Flash 1017.

* Sat Nov 28 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.39-1
- Choose a target release (--target=debian:13, ubuntu:24.04, ...).
- Only 64-bit targets are accepted.
- Stable log streaming (no SIGPIPE aborts) and no head pipelines.

* Sat Nov 28 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.38-1
- Associate the window with the desktop entry (correct task bar icon).

* Sat Nov 28 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.37-1
- Accept an install when a package manager hook fails.
- Treat package-provided find modules as evidence; ignore CMake's own modules.
- Name a CMake module that the project's finder rejects.
- Read find output even when the command exits non-zero.

* Fri Nov 27 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.36-1
- Build in the host distribution's own version (glibc compatibility).
- Relabel the workspace mount for SELinux (openSUSE/Fedora).
- Heal an outdated rustc (lock file version 4) and an outdated g++.
- Fix ABI misclassification, CMake module lookup and verification.
- Never stage badges as the app icon; no duplicate log files.

* Fri Nov 27 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.35-1
- Optional prebuilt builder images per distribution (git2pkg-builder:*).
- Native packaging through the project's own debian/ or *.spec.
- CMake installs under /usr; versions from git tags; license from LICENSE files.
- Clear failure diagnoses, in-run toolchain heal, shallow submodules.
- Only direct DT_NEEDED libraries as Arch dependencies.

* Tue Nov 24 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.34-1
- Build only the Cargo binaries selected by the project packaging manifest.
- Document that source-archive input is deferred to beta.1.

* Mon Nov 23 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.33-1
- Select Cargo application binaries from project packaging manifests and Cargo metadata.
- Read description, license and URL from project manifests and stage documentation/license files.
- Compress Arch packages with zstd level 19.

* Mon Nov 23 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.32-1
- Prefer project-named Cargo binaries when staging a package.
- Add curated release notes with a generated fallback.

* Mon Nov 23 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.31-1
- Validate the selected container engine and show concise installation hints.
- Localize the support-scope information box in all five READMEs.

* Mon Nov 23 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.30-1
- Reject packages whose desktop entry references a missing executable.
- Refresh cached repositories to the remote default branch before reuse.

* Mon Nov 23 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.29-1
- Workspace/log retry fixes, distro-aware build scripts, pre-install verification and early ABI diagnosis.

* Mon Nov 23 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.28-1
- CMake finder, context-aware dependency and prefix fixes; document the supported scope.

* Mon Nov 23 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.27-1
- Remove the misleading build progress percentage from the GUI.

* Sun Nov 22 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~alpha.26-1
- Native RPM package for 0.2.0-alpha.26.
