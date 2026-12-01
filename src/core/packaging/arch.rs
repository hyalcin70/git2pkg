//! Arch/CachyOS: `.pkg.tar.zst` über `makepkg`.

use super::{line_echo, metadata_line, PackageContext};

pub fn script(ctx: &PackageContext<'_>) -> Vec<String> {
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
            "rm -f /work/src/*-debug-*.pkg.tar.zst".to_string(),
            "cp /work/src/*.pkg.tar.zst /work/dist/".to_string(),
        ]);
        return lines;
    }

    // Generischer Weg: erst bauen und nach /work/out stagen, dann Laufzeit-
    // abhängigkeiten aus den erzeugten Binaries ermitteln und makepkg aufrufen.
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
    lines.push(
        r#"# Nur direkte Abhaengigkeiten (DT_NEEDED) auffuehren: `ldd` liefert auch
# transitive Bibliotheken, die native Pakete nicht als Abhaengigkeit nennen.
# Der ldconfig-Cache wird einmal gelesen: eine Pipe, die frueh endet
# (`awk ... exit`), wuerde unter `pipefail` als SIGPIPE (141) abbrechen.
ld_cache=$(ldconfig -p 2>/dev/null || true)
for binary in $(find /work/out/usr/bin /work/out/usr/sbin /work/out/usr/games /work/out/usr/lib /work/out/usr/lib64 /work/out/usr/libexec -type f -perm -u+x 2>/dev/null); do
  for soname in $(readelf -d "$binary" 2>/dev/null | awk '/\(NEEDED\)/ {gsub(/[\[\]]/, "", $NF); print $NF}'); do
    lib=$(awk -v s="$soname" '$1 == s && $NF !~ /lib32/ && !found { print $NF; found = 1 }' <<< "$ld_cache")
    [ -n "$lib" ] || continue
    # Nur ein gueltiger Paketname: `pacman -Qoq` kann mehrere Zeilen liefern.
    package=$(pacman -Qoq "$lib" 2>/dev/null | awk '!/^lib32-/ && /^[a-zA-Z0-9@._+-]+$/ && !found { print; found = 1 }' || true)
    [ -n "$package" ] && depends+=("$package")
  done
done
# Icons unter hicolor/ brauchen das Icon-Theme-Paket; ohne es fehlt die
# Standardgroesse im Desktop-Menue.
if [ -d /work/out/usr/share/icons/hicolor ]; then
  depends+=("hicolor-icon-theme")
fi
# Ein Python-CLI-Paket braucht den Interpreter.
if [ -f /work/g2p_python ]; then
  depends+=("python")
fi
mapfile -t depends < <(printf '%s\n' "${depends[@]}" | sort -u)
dep_line=""
for package in "${depends[@]}"; do
  dep_line="$dep_line $package"
done
# dlopen-Kandidaten nur vorschlagen, nie als harte Abhaengigkeit.
opt_line=""
if [ -s /work/g2p_optional_deps ]; then
  while IFS= read -r pkg; do
    [ -n "$pkg" ] || continue
    case " $dep_line " in *" $pkg "*) continue ;; esac
    opt_line="$opt_line $pkg"
  done < /work/g2p_optional_deps
fi"#.to_string(),
    );
    // Direkte Paketierung: Quellen sind bereits gebaut und nach /work/out
    // gestagt. Ein .pkg.tar.zst mit .PKGINFO/.MTREE ist deterministisch und
    // braucht weder makepkg noch fakeroot.
    let version = super::arch_version(ctx.version);
    lines.push("mkdir -p /work/pkg /work/dist".to_string());
    lines.push(format!(
        r#"installed_size=$(du -sb /work/out 2>/dev/null | cut -f1)
# Alle gestagten Wurzelverzeichnisse einpacken, nicht nur usr/: Projekte legen
# auch /etc, /opt oder /var ab, die sonst stillschweigend fehlen wuerden.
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
# Das Feld im .PKGINFO heisst `optdepend` (Singular). Mit `optdepends` schreibt
# man zwar den PKGBUILD-Namen, pacman ignoriert die Zeile aber stillschweigend:
# die Empfehlung fehlt dann in der lokalen Datenbank und in `pacman -Qip`.
for opt in $opt_line; do echo "optdepend = $opt" >> /work/out/.PKGINFO; done
# Konfigurationsdateien als `backup` markieren (Arch-Gegenstueck zu conffiles).
# Gelesen wird zeilenweise: `for conf in $(find ...)` zerlegt Pfade mit
# Leerzeichen in mehrere Eintraege und schreibt dann falsche `backup`-Zeilen.
if [ -d /work/out/etc ]; then
  while IFS= read -r conf; do
    echo "backup = $conf" >> /work/out/.PKGINFO
  done < <(cd /work/out && find etc -type f 2>/dev/null || true)
fi
(cd /work/out && bsdtar -czf .MTREE --format=mtree --options="!all,use-set,type,uid,gid,mode,time,size,md5,sha256,link" .PKGINFO "${{entries[@]}}")
(cd /work/out && bsdtar --zstd --options zstd:compression-level=20 -cf "/work/dist/{name}-{version}-1-{arch}.pkg.tar.zst" .PKGINFO .MTREE "${{entries[@]}}")
rm -f /work/out/.PKGINFO /work/out/.MTREE"#,
        name = ctx.name,
        version = version,
        description = metadata_line(ctx.description),
        license = metadata_line(ctx.license),
        url = metadata_line(ctx.url),
        arch = ctx.arch.arch(),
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
    fn in_tree_pkgbuild_setzt_cargo_target_dir() {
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
            description: "Test package",
            license: "MIT",
            url: "https://example.invalid",
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains("export CARGO_TARGET_DIR=/work/cargo-target"));
        assert!(script.contains("makepkg -s --noconfirm"));
    }

    #[test]
    fn eigenes_pkgbuild_nutzt_cargo_target_dir() {
        let pkgbuild = include_str!("../../../packaging/PKGBUILD");
        assert!(pkgbuild.contains("${CARGO_TARGET_DIR:-target}/release"));
        assert!(!pkgbuild.contains("install -Dm755 \"target/release"));
    }

    #[test]
    fn generiertes_paket_enthaelt_pkginfo_und_depends() {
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
            description: "Test package",
            license: "MIT",
            url: "https://example.invalid",
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains("pacman -Qoq"));
        assert!(script.contains("NEEDED"));
        assert!(script.contains("pacman -Qoq"));
        assert!(script.contains(".PKGINFO"));
        assert!(script.contains("depend = $dep"));
        // /etc-Dateien werden als Backup markiert.
        assert!(script.contains("backup = $conf"), "{script}");
        assert!(script.contains("bsdtar --zstd"));
        // /etc, /opt und /var duerfen nicht verloren gehen.
        assert!(script.contains("ls -A | grep -vxE"), "{script}");
        assert!(script.contains("${entries[@]}"), "{script}");
        assert!(script.contains("zstd:compression-level=20"));
        assert!(script.contains("hicolor-icon-theme"), "{script}");
        assert!(script.contains("g2p_python"), "{script}");
        // `.PKGINFO` schreibt das Feld im Singular: `optdepend`. Ein echtes
        // Arch-Paket belegt es (aufgezeichnet aus ark-26.08.3:
        // "optdepend = arj: ARJ format support"); `optdepends` ignoriert pacman
        // stillschweigend, die Empfehlung fehlt dann in der lokalen Datenbank.
        assert!(script.contains("optdepend = $opt"), "{script}");
        assert!(!script.contains("optdepends = $opt"), "{script}");
        assert!(script.contains("g2p_optional_deps"), "{script}");
        assert!(script.contains("pkgver = 1.0.0_beta.1-1"));
        assert!(!script.contains("makepkg -s --noconfirm"));
    }

    #[test]
    fn cmake_buildschritt_ist_fail_fast() {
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
            description: "Test package",
            license: "MIT",
            url: "https://example.invalid",
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains("if ! ( cd /work/src && cmake -S . -B build"));
        assert!(script.contains("step failed - aborting"));
    }

    #[test]
    fn cargo_package_schritt_installiert_binaries_aus_beiden_ordnern() {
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
