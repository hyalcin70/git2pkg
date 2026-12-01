//! Debian/Ubuntu/Mint: `.deb` mit echter `Depends`-Ermittlung.

use super::{line_echo, metadata_line, PackageContext};

/// Haengt einen Abhaengigkeitseintrag ohne Duplikat an `$depends` an.
///
/// Eintraege werden mit `", "` verbunden, also muss die Pruefung beide Formen
/// kennen: `",x,"` (erster Eintrag) und `", x,"` (alle folgenden). Wer nur die
/// erste prueft, verdoppelt jeden Eintrag ab dem zweiten - genau so kam
/// `libgcc-s1` doppelt in das Feld `Depends` eines echten Pakets, weil
/// `libc6` immer an erster Stelle steht und `libgcc-s1` an zweiter.
const ADD_DEP: &str = r#"add_dep() {
  case ",$depends," in
    *",$1,"*|*", $1,"*) ;;
    *) depends="${depends:+$depends, }$1" ;;
  esac
}"#;

pub fn script(ctx: &PackageContext<'_>) -> Vec<String> {
    let package_version = super::tilde_version(ctx.version);
    let mut lines = vec![line_echo("[pkg] building Debian package")];
    // Bringt das Projekt seine eigene Debian-Paketierung mit, uebernimmt
    // `dpkg-buildpackage` mit *seinem* Rezept: Dateilayout, Abhaengigkeiten und
    // Doku-Regeln kommen dann von dh statt von unseren generierten Schritten.
    // Schlaegt das fehl (z. B. fehlende Build-Depends), laeuft der generische
    // Weg unveraendert weiter.
    let ok_marker = crate::core::container::OK_MARKER;
    lines.push(format!(
        r#"if [ -f /work/src/debian/control ] && [ -f /work/src/debian/rules ]; then
  echo '[pkg] in-tree Debian packaging detected - using dpkg-buildpackage' >&2
  if ( cd /work/src && dpkg-buildpackage -b -us -uc -tc >/dev/null 2>&1 ); then
    got=0
    for candidate in /work/*.deb; do
      case "$candidate" in *-dbgsym_*|*-dbg_*|*.ddeb) continue;; esac
      if dpkg-deb -c "$candidate" 2>/dev/null | grep -E 'usr/(bin|sbin|lib|lib64|share)/' >/dev/null; then
        cp "$candidate" /work/dist/
        echo "[pkg] native package: $(basename "$candidate")" >&2
        got=1
      fi
    done
    if [ "$got" = 1 ]; then
      echo '{ok_marker}'
      exit 0
    fi
  fi
  echo '[pkg] in-tree packaging failed - using the generated build' >&2
fi"#
    ));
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
    lines.push("mkdir -p /work/deb/DEBIAN /work/debian /work/deb/usr/bin /work/deb/usr/lib /work/deb/usr/share".to_string());
    // Erst stagen, dann Abhaengigkeiten ermitteln: `dpkg-shlibdeps` braucht
    // das DEBIAN-Verzeichnis, sonst kann es `$ORIGIN` nicht aufloesen.
    lines.push("cp -a /work/out/. /work/deb/".to_string());
    lines.push(
        "pkgdir=/work/deb && strip --strip-unneeded \"$pkgdir\"/usr/bin/* 2>/dev/null || true"
            .to_string(),
    );
    // Debian verlangt `/usr/share/doc/<paket>/copyright` (Policy 12.5) und ein
    // `changelog.Debian.gz` (Policy 12.7). Beides entsteht aus dem, was das
    // Projekt selbst mitbringt. Lizenzen gehoeren auf Debian dorthin und nicht
    // zusaetzlich nach `/usr/share/licenses` (das ist die Arch-Konvention).
    lines.push(format!(
        r#"docdir=/work/deb/usr/share/doc/{name}
mkdir -p "$docdir"
{{
  echo 'This package was built automatically by git2pkg from {url}.'
  echo
  echo 'Upstream project: {name} {version}'
  echo 'Upstream license: {license}'
  echo
  echo 'The verbatim license and attribution files of the upstream project ship'
  echo 'with this package in this directory; their text follows below.'
}} > "$docdir/copyright"
for license_file in "$docdir"/LICENSE* "$docdir"/COPYING* "$docdir"/NOTICE* "$docdir"/AUTHORS*; do
  [ -f "$license_file" ] || continue
  case "$license_file" in *THIRD-PARTY*) continue ;; esac
  printf '\n===== %s =====\n\n' "$(basename "$license_file")" >> "$docdir/copyright"
  cat "$license_file" >> "$docdir/copyright"
done
{{
  echo '{name} ({version}) unstable; urgency=medium'
  echo
  echo '  * Package built automatically by git2pkg from {url}.'
  echo
  echo " -- git2pkg <noreply@example.invalid>  $(LC_ALL=C date -R)"
}} | gzip -9n > "$docdir/changelog.Debian.gz"
rm -rf /work/deb/usr/share/licenses/{name}
rmdir /work/deb/usr/share/licenses 2>/dev/null || true"#,
        name = ctx.name,
        version = package_version,
        url = metadata_line(ctx.url),
        license = metadata_line(ctx.license),
    ));
    lines.push(format!(
        "cat > /work/debian/control <<CONTROL_EOF\nSource: {name}\nPackage: {name}\nVersion: {version}\nSection: utils\nPriority: optional\nArchitecture: {arch}\nMaintainer: git2pkg <noreply@example.invalid>\nHomepage: {url}\nDescription: {description}\nCONTROL_EOF",
        name = ctx.name,
        version = package_version,
        arch = ctx.arch.deb(),
        url = metadata_line(ctx.url),
        description = metadata_line(ctx.description),
    ));
    if !ctx.optional_deps.is_empty() {
        let list = ctx
            .optional_deps
            .iter()
            .map(|dep| format!("\"{dep}\""))
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(format!("printf '%s\\n' {list} >> /work/g2p_optional_deps"));
    }
    lines.push("depends=\"\"".to_string());
    lines.push(ADD_DEP.to_string());
    if !ctx.runtime_deps.is_empty() {
        let list = ctx
            .runtime_deps
            .iter()
            .map(|dep| format!("\"{dep}\""))
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(format!("for entry in {list}; do add_dep \"$entry\"; done"));
    }
    lines.push(
        r#"# Mehrere Binaries nennen oft dieselbe Abhaengigkeit; Duplikate fliegen raus,
# die Reihenfolge bleibt erhalten (wie beim Arch-Pfad mit sort -u).
# Bibliothekspfade einmal sammeln: libexec, lib64 und die Multiarch-Verzeichnisse
# enthalten ebenfalls Programme und private Bibliotheken.
deps_libs=""
for dir in /work/deb/usr/bin /work/deb/usr/sbin /work/deb/usr/lib /work/deb/usr/lib64 /work/deb/usr/lib/* /work/deb/usr/libexec /work/deb/usr/games; do
  [ -d "$dir" ] && deps_libs="$deps_libs -l$dir"
done
while IFS= read -r -d '' binary; do
  # Nur die echte Substvar-Zeile uebernehmen; Warnungen/Hinweise von
  # dpkg-shlibdeps sind keine Paketnamen.
  status=0
  deps_out=$(cd /work && dpkg-shlibdeps -O -e "$binary" $deps_libs 2>&1) || status=$?
  value=$(printf '%s\n' "$deps_out" | sed -n 's/^shlibs:Depends=//p')
  if [ "$status" != 0 ] && [ -z "$value" ]; then
    echo "[warn] dpkg-shlibdeps found no dependencies for $binary - retrying without missing-library errors" >&2
    deps_out=$(cd /work && dpkg-shlibdeps --ignore-missing-info -O -e "$binary" $deps_libs 2>&1) || status=$?
    value=$(printf '%s\n' "$deps_out" | sed -n 's/^shlibs:Depends=//p')
  fi
  [ -n "$value" ] || continue
  old_ifs=$IFS
  IFS=','
  for entry in $value; do
    entry=$(printf '%s' "$entry" | sed 's/^ *//; s/ *$//')
    [ -n "$entry" ] || continue
    valid=$(printf '%s\n' "$entry" | grep -E '^[a-z0-9][a-z0-9+.:-]*( \([<>=~]+ [^)]+\))?( \| [a-z0-9][a-z0-9+.:-]*( \([<>=~]+ [^)]+\))?)?$' || true)
    [ -n "$valid" ] || continue
    add_dep "$entry"
  done
  IFS=$old_ifs
done < <(find /work/deb/usr/bin /work/deb/usr/sbin /work/deb/usr/lib /work/deb/usr/lib64 /work/deb/usr/libexec /work/deb/usr/games -type f -perm -u+x -print0 2>/dev/null || true)
# Icons unter hicolor/ brauchen das Icon-Theme-Paket.
if [ -d /work/deb/usr/share/icons/hicolor ]; then
  case ",$depends," in
    *",hicolor-icon-theme,"*|*", hicolor-icon-theme,"*|*",hicolor-icon-theme ("*) ;;
    *) depends="${depends:+$depends, }hicolor-icon-theme" ;;
  esac
fi
# Ein Python-CLI-Paket braucht den Interpreter.
if [ -f /work/g2p_python ]; then
  case ",$depends," in
    *",python3,"*|*", python3,"*) ;;
    *) depends="${depends:+$depends, }python3" ;;
  esac
fi
# dlopen-Kandidaten sind Vorschlaege, keine harten Abhaengigkeiten.
recommends=""
if [ -s /work/g2p_optional_deps ]; then
  while IFS= read -r pkg; do
    [ -n "$pkg" ] || continue
    # Versionierte Abhaengigkeiten wie `libc6 (>= 2.34)` ebenfalls erkennen.
    # dpkg-shlibdeps trennt mit ", ", der erste Eintrag hat kein fuehrendes
    # Leerzeichen. Beide Formen muessen als bereits vorhanden gelten.
    case ",$depends," in *",$pkg,"*|*", $pkg,"*|*",$pkg ("*|*", $pkg ("*) continue ;; esac
    case ",$recommends," in *",$pkg,"*|*", $pkg,"*) continue ;; esac
    recommends="${recommends:+$recommends, }$pkg"
  done < /work/g2p_optional_deps
fi"#.to_string(),
    );
    // `Installed-Size` erwartet dpkg in KiB; ohne das Feld meldet `apt show`
    // eine Groesse von 0, lintian beanstandet es als fehlend.
    lines.push(
        "installed_size=$(du -k -s --apparent-size /work/deb 2>/dev/null | cut -f1)".to_string(),
    );
    lines.push(format!(
        "{{ echo 'Package: {name}'; echo 'Version: {version}'; echo 'Section: utils'; echo 'Priority: optional'; echo 'Architecture: {arch}'; if [ -n \"$depends\" ]; then echo \"Depends: $depends\"; fi; if [ -n \"$recommends\" ]; then echo \"Recommends: $recommends\"; fi; echo 'Maintainer: git2pkg <noreply@example.invalid>'; echo 'Homepage: {url}'; echo \"Installed-Size: ${{installed_size:-0}}\"; echo 'Description: {description}'; }} > /work/deb/DEBIAN/control",
        name = ctx.name,
        version = package_version,
        arch = ctx.arch.deb(),
        url = metadata_line(ctx.url),
        description = metadata_line(ctx.description),
    ));
    // Konfigurationsdateien unter /etc gehoeren in `conffiles`, damit dpkg sie
    // bei einem Upgrade nicht ueberschreibt.
    lines.push(
        r#"if [ -d /work/deb/etc ]; then (cd /work/deb && find etc -type f | sed 's|^|/|') > /work/deb/DEBIAN/conffiles; fi"#.to_string(),
    );
    lines.push(format!(
        "fakeroot dpkg-deb --build /work/deb /work/dist/{}_{}_{}.deb",
        ctx.name,
        package_version,
        ctx.arch.deb()
    ));
    lines.push("rm -f /work/dist/*-dbgsym*.deb".to_string());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::container::BuildStrategy;
    use crate::core::distro::DistroFamily;
    use crate::core::packaging::PackageArch;

    #[test]
    fn vorabversionen_sortieren_unter_der_endversion() {
        // `dpkg --compare-versions 0.2.0.alpha.39 gt 0.2.0` ist wahr - die
        // Alpha wuerde die Endversion blockieren. Mit Tilde nicht.
        let cases = [
            ("0.2.0.alpha.39", "0.2.0~alpha.39"),
            ("1.2.3.beta.4", "1.2.3~beta.4"),
            ("2.1.0.rc1", "2.1.0~rc1"),
            ("1.0.0.pre1", "1.0.0~pre1"),
            ("1.0.0", "1.0.0"),
            ("3.4.5.6", "3.4.5.6"),
            ("1.0.0.rcs", "1.0.0.rcs"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                super::super::tilde_version(input),
                expected,
                "Version: {input:?}"
            );
        }
    }

    #[test]
    fn paketname_und_control_tragen_die_tilde() {
        let ctx = PackageContext {
            name: "example-app",
            version: "0.2.0.alpha.39",
            family: &DistroFamily::Debian,
            strategy: BuildStrategy::Default,
            has_pkgbuild: false,
            arch: PackageArch::Amd64,
            description: "Example application",
            license: "MIT",
            url: "https://example.invalid/app",
            build_step: "true",
            install_step: "true",
            asset_step: "true",
            runtime_deps: &[],
            optional_deps: &[],
        };
        let script = script(&ctx).join("\n");
        assert!(
            script.contains("example-app_0.2.0~alpha.39_amd64.deb"),
            "{script}"
        );
        assert!(!script.contains("example-app_0.2.0.alpha.39_amd64.deb"));
        assert!(script.contains("Version: 0.2.0~alpha.39"));
        assert!(script.contains("DEBIAN/conffiles"), "{script}");
    }

    #[test]
    fn eigenes_debian_verzeichnis_nutzt_dpkg_buildpackage() {
        let ctx = PackageContext {
            name: "example-app",
            version: "1.0.0",
            family: &DistroFamily::Debian,
            strategy: BuildStrategy::Default,
            has_pkgbuild: false,
            arch: PackageArch::Amd64,
            description: "Example application",
            license: "MIT",
            url: "https://example.invalid/app",
            build_step: "true",
            install_step: "true",
            asset_step: "true",
            runtime_deps: &[],
            optional_deps: &[],
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains("[ -f /work/src/debian/control ]"));
        assert!(script.contains("dpkg-buildpackage -b -us -uc -tc"));
        assert!(script.contains("in-tree packaging failed - using the generated build"));
        assert!(script.contains("cp \"$candidate\" /work/dist/"));
        assert!(script.contains("*-dbgsym_*|*-dbg_*|*.ddeb"));
    }

    #[test]
    fn control_enthaelt_dynamic_depends() {
        let family = DistroFamily::Debian;
        let ctx = PackageContext {
            name: "repo",
            version: "1.0.0",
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
        assert!(script.contains("Source: repo"));
        assert!(script.contains("dpkg-shlibdeps -O"));
        assert!(script.contains("if [ -n \"$depends\" ]"));
        assert!(script.contains("Depends: $depends"));
        assert!(script.contains("hicolor-icon-theme"), "{script}");
        assert!(script.contains("g2p_python"), "{script}");
        assert!(script.contains("Recommends: $recommends"), "{script}");
        assert!(script.contains("g2p_optional_deps"), "{script}");
        assert!(script.contains("Architecture: amd64"));
        assert!(script.contains("--strip-unneeded"));
    }

    #[test]
    fn cargo_install_step_beruecksichtigt_cargo_target_dir() {
        let family = DistroFamily::Debian;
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
    }

    /// Aufgezeichnete Ausgabe von `dpkg-shlibdeps -O` fuer die zwei Binaries
    /// eines echten Pakets: beide linken gegen libc und libgcc, `libc6` steht
    /// jeweils an erster Stelle. Ohne die Form `", x,"` in der Pruefung landete
    /// `libgcc-s1` doppelt im Feld `Depends`.
    #[test]
    fn shlibdeps_duplikate_werden_nicht_verdoppelt() {
        let recorded = [
            "libc6 (>= 2.39), libgcc-s1 (>= 4.2)",
            "libc6 (>= 2.39), libgcc-s1 (>= 4.2)",
        ];
        let mut entries = Vec::new();
        for line in recorded {
            for entry in line.split(", ") {
                entries.push(format!("'{}'", entry));
            }
        }
        let program = format!(
            "depends=\"\"\n{}\nfor entry in {}; do add_dep \"$entry\"; done\nprintf '%s' \"$depends\"",
            super::ADD_DEP,
            entries.join(" ")
        );
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(&program)
            .output()
            .expect("bash");
        assert!(out.status.success(), "{program}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "libc6 (>= 2.39), libgcc-s1 (>= 4.2)",
            "{program}"
        );
    }

    /// Die generierte Paketierung muss dieselbe Funktion verwenden, sonst
    /// prueft der Test eine Kopie der Logik statt den Code.
    #[test]
    fn paketierung_nutzt_add_dep_fuer_shlibdeps_und_runtime_deps() {
        let family = DistroFamily::Debian;
        let ctx = PackageContext {
            name: "example-app",
            version: "1.0.0",
            family: &family,
            strategy: BuildStrategy::Default,
            has_pkgbuild: false,
            arch: PackageArch::Amd64,
            build_step: "true",
            install_step: "true",
            asset_step: "true",
            runtime_deps: &["example-runtime".to_string()],
            optional_deps: &[],
            description: "Example application",
            license: "MIT",
            url: "https://example.invalid/app",
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains(super::ADD_DEP), "{script}");
        assert!(script.contains("do add_dep \"$entry\"; done"), "{script}");
        assert!(!script.contains("*\",$entry,\"*) ;;"), "{script}");
    }

    /// Debian verlangt `copyright` und `changelog.Debian.gz` im Doku-Verzeichnis
    /// (Policy 12.5/12.7) sowie `Installed-Size` im Control-Feld. Ein
    /// `/usr/share/licenses/<paket>` ist Arch-Konvention und wird hier nicht
    /// zusaetzlich gestagt.
    #[test]
    fn debian_paket_traegt_copyright_changelog_und_installed_size() {
        let family = DistroFamily::Debian;
        let ctx = PackageContext {
            name: "example-app",
            version: "1.2.3",
            family: &family,
            strategy: BuildStrategy::Default,
            has_pkgbuild: false,
            arch: PackageArch::Amd64,
            build_step: "true",
            install_step: "true",
            asset_step: "true",
            runtime_deps: &[],
            optional_deps: &[],
            description: "Example application",
            license: "MIT OR Apache-2.0",
            url: "https://example.invalid/app",
        };
        let script = script(&ctx).join("\n");
        assert!(
            script.contains("docdir=/work/deb/usr/share/doc/example-app"),
            "{script}"
        );
        assert!(script.contains("> \"$docdir/copyright\""), "{script}");
        assert!(script.contains("changelog.Debian.gz"), "{script}");
        assert!(script.contains("gzip -9n"), "{script}");
        // Lizenztexte landen im copyright, nicht als Kopie im Archiv.
        assert!(script.contains("LICENSE*") && script.contains("THIRD-PARTY*"));
        assert!(
            script.contains("Installed-Size: ${installed_size:-0}"),
            "{script}"
        );
        assert!(
            script.contains("rm -rf /work/deb/usr/share/licenses/example-app"),
            "{script}"
        );
    }
}
