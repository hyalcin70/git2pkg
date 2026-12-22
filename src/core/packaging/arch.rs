//! Arch/CachyOS: `.pkg.tar.zst` via `makepkg`.

use super::{line_echo, metadata_line, PackageContext};

/// Removes the debug packages `makepkg` produced. They are recognized by their
/// metadata, not by the file name: a real package may contain `-debug-`.
fn remove_debug_packages_step(dir: &str) -> String {
    format!(
        r#"for pkgfile in {dir}/*-debug-*.pkg.tar.zst; do
  [ -f "$pkgfile" ] || continue
  if bsdtar -xOqf "$pkgfile" .PKGINFO 2>/dev/null | grep -x 'xdata = pkgtype=debug' >/dev/null; then
    rm -f -- "$pkgfile"
  fi
done"#
    )
}

pub fn script(ctx: &PackageContext<'_>) -> Vec<String> {
    let target = ctx.target;
    let mut lines = vec![
        line_echo("[pkg] building Arch package"),
        "id builder >/dev/null 2>&1 || useradd -m -s /bin/bash builder".to_string(),
        "echo 'builder ALL=(ALL) NOPASSWD: /usr/bin/pacman' > /etc/sudoers.d/git2pkg-builder && chmod 440 /etc/sudoers.d/git2pkg-builder".to_string(),
    ];

    if ctx.has_pkgbuild
        && ctx.strategy != crate::core::container::BuildStrategy::DirectStagingFallback
    {
        lines.extend([
            line_echo("[pkgbuild] using existing PKGBUILD directly from the repository (makepkg in /work/src)"),
            "rm -f /work/src/*.pkg.tar.zst".to_string(),
            "mkdir -p /work/cargo-target /work/cargo-home /work/ccache".to_string(),
            "chown -R builder:builder /work/src /work/dist /work/cargo-target /work/cargo-home /work/ccache".to_string(),
            "su builder -c 'export CARGO_TARGET_DIR=/work/cargo-target; export CARGO_HOME=/work/cargo-home; export CCACHE_DIR=/work/ccache; cd /work/src && makepkg -s --noconfirm'".to_string(),
            remove_debug_packages_step("/work/src"),
            format!(
                r#"for pkgfile in /work/src/*.pkg.tar.zst; do
  [ -f "$pkgfile" ] || continue
  cp "$pkgfile" "/work/dist/$(basename "$pkgfile" .pkg.tar.zst)-{target}.pkg.tar.zst"
done"#
            ),
        ]);
        return lines;
    }

    // Generic path: build and stage into /work/out first, then determine the
    // runtime dependencies from the built binaries and call makepkg.
    lines.push(super::run_step(&format!(
        "cd /work/src && {}",
        ctx.build_step
    )));
    lines.push(super::run_step(&format!(
        "cd /work/src && pkgdir=/work/out && {} && {}",
        ctx.install_step, ctx.asset_step
    )));
    lines.push(format!(
        "pkgdir=/work/out; {}",
        super::build_path_warning_step()
    ));
    lines.push(super::dlopen_optional_step().to_string());
    if !ctx.optional_deps.is_empty() {
        let list = ctx
            .optional_deps
            .iter()
            .map(|dep| format!("\"{dep}\""))
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(format!("printf '%s\\n' {list} >> /work/g2p_optional_deps"));
    }
    let runtime = ctx
        .runtime_deps
        .iter()
        .map(|dep| format!("\"{dep}\""))
        .collect::<Vec<_>>()
        .join(" ");
    lines.push(format!("depends=({runtime})"));
    // A Python dependency that the repositories do not ship would make the
    // installer fail; it becomes a suggestion instead.
    lines.push(super::python_repo_check_function(ctx.family));
    lines.push("g2p_deps=(\"${depends[@]}\")".to_string());
    lines.push(super::python_dependency_filter_step().to_string());
    lines.push("depends=(\"${g2p_deps[@]}\")".to_string());
    lines.push(
        "for pkg in $g2p_python_missing; do echo \"$pkg\" >> /work/g2p_optional_deps; done"
            .to_string(),
    );
    lines.push(
        r#"# List only direct dependencies (DT_NEEDED): `ldd` also reports
# transitive libraries that native packages do not name as a dependency.
# The ldconfig cache is read once: a pipe that ends early
# (`awk ... exit`) would abort as SIGPIPE (141) under `pipefail`.
ld_cache=$(ldconfig -p 2>/dev/null || true)
for binary in $(find /work/out/usr/bin /work/out/usr/sbin /work/out/usr/games /work/out/usr/lib /work/out/usr/lib64 /work/out/usr/libexec -type f -perm -u+x 2>/dev/null); do
  for soname in $(readelf -d "$binary" 2>/dev/null | awk '/\(NEEDED\)/ {gsub(/[\[\]]/, "", $NF); print $NF}'); do
    lib=$(awk -v s="$soname" '$1 == s && $NF !~ /lib32/ && !found { print $NF; found = 1 }' <<< "$ld_cache")
    [ -n "$lib" ] || continue
    # Only a valid package name: `pacman -Qoq` can report several lines.
    package=$(pacman -Qoq "$lib" 2>/dev/null | awk '!/^lib32-/ && /^[a-zA-Z0-9@._+-]+$/ && !found { print; found = 1 }' || true)
    [ -n "$package" ] && depends+=("$package")
  done
done
# Icons under hicolor/ need the icon theme package; without it the
# default size is missing in the desktop menu.
if [ -d /work/out/usr/share/icons/hicolor ]; then
  depends+=("hicolor-icon-theme")
fi
# A Python CLI package needs the interpreter.
if [ -f /work/g2p_python ]; then
  depends+=("python")
fi
mapfile -t depends < <(printf '%s\n' "${depends[@]}" | sort -u)
dep_line=""
for package in "${depends[@]}"; do
  dep_line="$dep_line $package"
done
# Only suggest dlopen candidates, never as a hard dependency.
opt_line=""
if [ -s /work/g2p_optional_deps ]; then
  while IFS= read -r pkg; do
    [ -n "$pkg" ] || continue
    case " $dep_line " in *" $pkg "*) continue ;; esac
    opt_line="$opt_line $pkg"
  done < /work/g2p_optional_deps
fi"#.to_string(),
    );
    // Direct packaging: sources are already built and staged into /work/out.
    // A .pkg.tar.zst with .PKGINFO/.MTREE is deterministic and needs
    // neither makepkg nor fakeroot.
    let version = super::arch_version(ctx.version);
    lines.push("mkdir -p /work/pkg /work/dist".to_string());
    lines.push(format!(
        r#"installed_size=$(du -sb /work/out 2>/dev/null | cut -f1)
# Pack all staged root directories, not only usr/: projects also place
# /etc, /opt or /var, which would otherwise be silently missing.
mapfile -t entries < <(cd /work/out && ls -A | grep -vxE '\.PKGINFO|\.MTREE') || true
if [ ${{#entries[@]}} -eq 0 ]; then
  echo '[pkg] nothing staged in /work/out - the install step produced no files' >&2
  exit 1
fi
cat > /work/out/.PKGINFO <<PKGINFO_EOF
pkgname = {name}
pkgbase = {name}
pkgver = {version}-1
pkgdesc = {description}
url = {url}
builddate = $(date +%s)
packager = git2pkg <noreply@example.invalid>
size = $installed_size
arch = {arch}
license = {license}
PKGINFO_EOF
for dep in $dep_line; do echo "depend = $dep" >> /work/out/.PKGINFO; done
# The field in .PKGINFO is `optdepend` (singular). With `optdepends` one writes
# the PKGBUILD name, but pacman silently ignores the line:
# the recommendation is then missing in the local database and in `pacman -Qip`.
for opt in $opt_line; do echo "optdepend = $opt" >> /work/out/.PKGINFO; done
# A package that ships a shared library must provide its SONAME. Otherwise
# pacman refuses to replace a distribution package other packages depend on
# (`libcurl.so=4-64` is required by libelf, pacman and rust, for example).
provides=""
while IFS= read -r -d '' lib; do
  soname=$(readelf -d "$lib" 2>/dev/null | sed -n 's/.*SONAME.*\[\(.*\)\].*/\1/p')
  case "$soname" in
    *".so."*)
      base="${{soname%%.so.*}}.so"
      ver="${{soname#*.so.}}"
      provides="$provides ${{base}}=${{ver}}-64"
      ;;
  esac
done < <(find /work/out/usr/lib /work/out/usr/lib64 -type f -name '*.so.*' -print0 2>/dev/null || true)
if [ -n "$provides" ]; then
  for provide in $(printf '%s\n' $provides | sort -u); do
    echo "provides = $provide" >> /work/out/.PKGINFO
  done
fi
# Mark configuration files as `backup` (Arch counterpart to conffiles).
# Read line by line: `for conf in $(find ...)` splits paths with
# spaces into several entries and then writes wrong `backup` lines.
if [ -d /work/out/etc ]; then
  while IFS= read -r conf; do
    echo "backup = $conf" >> /work/out/.PKGINFO
  done < <(cd /work/out && find etc -type f 2>/dev/null || true)
fi
(cd /work/out && bsdtar -czf .MTREE --format=mtree --options="!all,use-set,type,uid,gid,mode,time,size,md5,sha256,link" .PKGINFO "${{entries[@]}}")
(cd /work/out && bsdtar --zstd --options zstd:compression-level=20 -cf "/work/dist/{name}-{version}-1-{arch}-{target}.pkg.tar.zst" .PKGINFO .MTREE "${{entries[@]}}")
rm -f /work/out/.PKGINFO /work/out/.MTREE"#,
        name = ctx.name,
        version = version,
        description = metadata_line(ctx.description),
        license = metadata_line(ctx.license),
        url = metadata_line(ctx.url),
        arch = ctx.arch.arch(),
        target = ctx.target,
    ));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::container::BuildStrategy;
    use crate::core::distro::DistroFamily;
    use crate::core::packaging::PackageArch;

    #[test]
    fn only_makepkg_debug_packages_are_removed() {
        let dir = std::env::temp_dir().join(format!("git2pkg-debugpkg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, kind) in [
            ("example-debug-1.0-1-any.pkg.tar.zst", "debug"),
            ("example-debug-tool-1.0-1-any.pkg.tar.zst", "pkg"),
        ] {
            std::fs::write(dir.join(".PKGINFO"), format!("xdata = pkgtype={kind}\n")).unwrap();
            let packed = std::process::Command::new("bsdtar")
                .args(["--zstd", "-cf", file, ".PKGINFO"])
                .current_dir(&dir)
                .status();
            // Without bsdtar there is nothing to check.
            if !packed.map(|status| status.success()).unwrap_or(false) {
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
        }
        let status = std::process::Command::new("bash")
            .args(["-eo", "pipefail", "-c"])
            .arg(remove_debug_packages_step(&dir.display().to_string()))
            .status()
            .expect("bash");
        assert!(status.success());
        assert!(!dir.join("example-debug-1.0-1-any.pkg.tar.zst").exists());
        assert!(dir
            .join("example-debug-tool-1.0-1-any.pkg.tar.zst")
            .exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn in_tree_pkgbuild_sets_cargo_target_dir() {
        let family = DistroFamily::Arch;
        let ctx = PackageContext {
            name: "repo",
            version: "1.0.0",
            family: &family,
            strategy: BuildStrategy::Default,
            has_pkgbuild: true,
            arch: PackageArch::Amd64,
            build_step: "true",
            install_step: "true",
            asset_step: "true",
            runtime_deps: &[],
            optional_deps: &[],
            target: "test-target",
            description: "Test package",
            license: "MIT",
            url: "https://example.invalid",
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains("export CARGO_TARGET_DIR=/work/cargo-target"));
        assert!(script.contains("makepkg -s --noconfirm"));
    }

    #[test]
    fn own_pkgbuild_uses_cargo_target_dir() {
        let pkgbuild = include_str!("../../../packaging/PKGBUILD");
        assert!(pkgbuild.contains("${CARGO_TARGET_DIR:-target}/release"));
        assert!(!pkgbuild.contains("install -Dm755 \"target/release"));
    }

    #[test]
    fn generated_package_contains_pkginfo_and_depends() {
        let family = DistroFamily::Arch;
        let ctx = PackageContext {
            name: "repo",
            version: "1.0.0-beta.1",
            family: &family,
            strategy: BuildStrategy::Default,
            has_pkgbuild: false,
            arch: PackageArch::Amd64,
            build_step: "true",
            install_step: "true",
            asset_step: "true",
            runtime_deps: &[],
            optional_deps: &[],
            target: "test-target",
            description: "Test package",
            license: "MIT",
            url: "https://example.invalid",
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains("pacman -Qoq"));
        assert!(script.contains("NEEDED"));
        assert!(script.contains("pacman -Qoq"));
        assert!(script.contains(".PKGINFO"));
        assert!(script.contains("-test-target.pkg.tar.zst"), "{script}");
        assert!(script.contains("depend = $dep"));
        // /etc files are marked as backup.
        assert!(script.contains("backup = $conf"), "{script}");
        assert!(script.contains("bsdtar --zstd"));
        // /etc, /opt and /var must not get lost.
        assert!(script.contains("ls -A | grep -vxE"), "{script}");
        assert!(script.contains("${entries[@]}"), "{script}");
        assert!(script.contains("zstd:compression-level=20"));
        assert!(script.contains("hicolor-icon-theme"), "{script}");
        assert!(script.contains("g2p_python"), "{script}");
        // `.PKGINFO` writes the field in singular: `optdepend`. A real
        // Arch package proves it (recorded from ark-26.08.3:
        // "optdepend = arj: ARJ format support"); `optdepends` is silently
        // ignored by pacman, the recommendation then misses in the database.
        assert!(script.contains("optdepend = $opt"), "{script}");
        assert!(!script.contains("optdepends = $opt"), "{script}");
        // A shipped library must provide its SONAME (Arch dependency rule).
        assert!(script.contains("readelf -d"), "{script}");
        assert!(script.contains("provides = $provide"), "{script}");
        assert!(script.contains("-name '*.so.*'"), "{script}");
        assert!(script.contains("g2p_optional_deps"), "{script}");
        assert!(script.contains("pkgver = 1.0.0_beta.1-1"));
        assert!(!script.contains("makepkg -s --noconfirm"));
    }

    #[test]
    fn shipped_library_sonames_become_provides() {
        for (soname, expected) in [
            ("libsample.so.4", "libsample.so=4-64"),
            ("libsample.so.1.2", "libsample.so=1.2-64"),
        ] {
            let program = format!(
                r#"soname={soname}; base="${{soname%%.so.*}}.so"; ver="${{soname#*.so.}}"; printf '%s=%s-64' "$base" "$ver""#
            );
            let out = std::process::Command::new("bash")
                .arg("-c")
                .arg(&program)
                .output()
                .expect("bash");
            assert!(out.status.success(), "{program}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), expected, "{program}");
        }
    }

    #[test]
    fn cmake_build_step_is_fail_fast() {
        let family = DistroFamily::Arch;
        let ctx = PackageContext {
            name: "repo",
            version: "1.0.0",
            family: &family,
            strategy: BuildStrategy::Default,
            has_pkgbuild: false,
            arch: PackageArch::Amd64,
            build_step: "cmake -S . -B build && cmake --build build",
            install_step: "true",
            asset_step: "true",
            runtime_deps: &[],
            optional_deps: &[],
            target: "test-target",
            description: "Test package",
            license: "MIT",
            url: "https://example.invalid",
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains("if ! ( cd /work/src && cmake -S . -B build"));
        assert!(script.contains("step failed - aborting"));
    }

    #[test]
    fn cargo_package_step_installs_binaries_from_both_directories() {
        let family = DistroFamily::Arch;
        let install = crate::core::packaging::cargo_install_step("repo");
        let ctx = PackageContext {
            name: "repo",
            version: "1.0.0",
            family: &family,
            strategy: BuildStrategy::Default,
            has_pkgbuild: false,
            arch: PackageArch::Amd64,
            build_step: "true",
            install_step: &install,
            asset_step: "true",
            runtime_deps: &[],
            optional_deps: &[],
            target: "test-target",
            description: "Test package",
            license: "MIT",
            url: "https://example.invalid",
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains("${CARGO_TARGET_DIR:-target}/release"));
        assert!(script.contains("[ -d \"$directory\" ] || continue"));
        assert!(script.contains("/work/dist"));
        assert!(script.contains("install -Dm755"));
        assert!(script.contains("exit 1"));
    }
}
