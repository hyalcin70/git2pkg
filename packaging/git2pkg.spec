%global debug_package %{nil}

Name:           git2pkg
Version:        %{?git2pkg_version}%{!?git2pkg_version:0.2.0~beta.38}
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
* Mon Dec 28 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.38-1
- Replace remaining concrete product names in test fixtures with neutral
  placeholders (no functional change).

* Mon Dec 28 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.37-1
- Refine build-script flag extraction: skip case/loop blocks and
  developer/release/test/signing if branches (read else defaults), keep
  flags from ordinary build configuration conditions.

* Mon Dec 28 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.36-1
- Pass only local dependency prefixes in CMAKE_PREFIX_PATH when local deps
  exist (skip nested prefixes); projects treating CMAKE_PREFIX_PATH as one
  path string now configure correctly.
- Keep explicit /usr;/usr/local only for the system-only strategy.

* Mon Dec 28 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.35-1
- Complete repository URLs without a scheme with https:// in GUI and CLI
  before validation, cloning and cache keys.

* Mon Dec 28 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.34-1
- Discover local dependency install prefixes under deps-build/deps-install by
  their include/lib layout regardless of directory name, and pass them in
  CMAKE_PREFIX_PATH before the system paths.

* Mon Dec 28 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.33-1
- Read CMake flags only from unconditional build-script lines (ignore shell
  if/case/loop branches that select release or variant modes).
- Ignore developer/QA CI workflows (lint, tidy, format, coverage, analysis,
  docs) during CMake flag extraction.

* Thu Dec 24 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.32-1
- Ignore packaging/variant helper scripts and cross-compilation/RPATH switches
  when reading CMake flags.
- Keep project-installed desktop entries authoritative and require every
  desktop entry's executable during package verification.
- Drop restored CMakeCache.txt files so builds follow current flags.
- Ignore cross-sysroot CMake configs from MinGW packages, recognize CMake
  "Unable to locate <tool>" messages, and map Qt6Svg and lsblk on all four
  families.

* Thu Dec 24 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.31-1
- Drop staged shared libraries whose path a distribution package already owns,
  avoiding file conflicts from vendored copies while keeping own libraries
  and ELF-based runtime dependency detection.

* Wed Dec 23 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.30-1
- Detect a CMake project in src/ behind a root Makefile that only runs
  packaging/release helpers and configure it with cmake -S src -B build.
- Read options, version requirements and project metadata from the nested
  CMake manifest.
- Map Qt6LinguistTools and QtConcurrent headers to the right package on all
  four families and report unsatisfied CMake package version requirements.

* Wed Dec 23 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.29-1
- Address the remaining hardcoding and robustness review findings: word-based
  script matching, GUI Ubuntu target for Ubuntu-derived hosts, safer run-log
  creation, exact CMake module ownership, payload and debug package checks,
  Python lib64 and typelib handling, Node download checksum validation,
  XDG_CONFIG_HOME settings path, and correct native /opt and udev/systemd paths.
- Report GPL/LGPL/AGPL licences as -only unless the notice grants a later
  version.
- Package fixes: manifest binary fallback, dlopen candidates without a cap,
  versioned interpreters, and Arch debug packages removed by metadata.
