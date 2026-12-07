%global debug_package %{nil}

Name:           git2pkg
Version:        %{?git2pkg_version}%{!?git2pkg_version:0.2.0~beta.21}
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
* Wed Dec 02 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.3-1
- Fix duplicate entries in the Debian Depends field.
- Write the Arch OptDepends field under its real name (optdepend).
- Ship copyright, changelog and Installed-Size in Debian packages.
- Find optional dependencies even when the library is not installed.
- Recommend only versioned sonames the binary does not already link.
- Accept desktop entries that start a script below /usr/share.
- List only published milestones in the native changelogs.

* Tue Dec 01 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.2-1
- Stage man pages and standardized packaging/ system files.
- Skip systemd units whose Exec path is not packaged or provided.

* Tue Dec 01 2026 Hakan Yalçın <hyalcin70@github.com> - 0.2.0~beta.1-1
- First beta: release tarball built on Ubuntu 24.04 (glibc 2.39).
- VM matrix: Mint 22.3, Ubuntu 26.10, Fedora 45, openSUSE Tumbleweed.
- AGENTS.md restructured for agent readability.
