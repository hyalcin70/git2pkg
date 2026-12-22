//! Debian/Ubuntu/Mint: `.deb` with real `Depends` resolution.

use super::{line_echo, metadata_line, PackageContext};

/// Appends a dependency entry to `$depends` without a duplicate.
///
/// Entries are joined with `", "`. Two things have to be handled:
///
/// * the same entry can appear twice - `",x,"` (first entry) and `", x,"` (all
///   following). Checking only the first doubles every entry from the second
///   on, exactly how `libgcc-s1` ended up twice in the `Depends` field of a
///   real package because `libc6` always comes first.
/// * `dpkg-shlibdeps` runs once per ELF file, so the same package can arrive
///   with different version floors (`libc6 (>= 2.38)`, `libc6 (>= 2.14)`,
///   `libc6 (>= 2.39)`). Only the highest floor is kept.
const ADD_DEP: &str = r#"version_of() {
  local value
  case "$1" in
    *'>= '*) value="${1##*>= }"; printf '%s' "${value%)*}" ;;
    *) printf '' ;;
  esac
}
version_newer() {
  local greatest
  [ -z "$1" ] && return 1
  [ -z "$2" ] && return 0
  if command -v dpkg >/dev/null 2>&1; then
    dpkg --compare-versions "$1" gt "$2"
    return $?
  fi
  greatest=$(printf '%s\n%s\n' "$1" "$2" | sort -V | tail -n 1)
  [ "$greatest" = "$1" ] && [ "$1" != "$2" ]
}
add_dep() {
  local entry name kept placed saved_ifs item other
  entry="$1"
  name="${entry%% *}"
  name="${name%%(*}"
  kept=""
  placed=0
  saved_ifs="$IFS"
  IFS=','
  for item in $depends; do
    item="${item#"${item%%[![:space:]]*}"}"
    item="${item%"${item##*[![:space:]]}"}"
    [ -z "$item" ] && continue
    other="${item%% *}"
    other="${other%%(*}"
    if [ "$other" = "$name" ]; then
      if version_newer "$(version_of "$entry")" "$(version_of "$item")"; then
        item="$entry"
      fi
      placed=1
    fi
    kept="${kept:+$kept, }$item"
  done
  IFS="$saved_ifs"
  if [ "$placed" = 0 ]; then
    kept="${kept:+$kept, }$entry"
  fi
  depends="$kept"
}"#;

pub fn script(ctx: &PackageContext<'_>) -> Vec<String> {
    let package_version = super::tilde_version(ctx.version);
    let target = ctx.target;
    let mut lines = vec![line_echo("[pkg] building Debian package")];
    // If the project ships its own Debian packaging, `dpkg-buildpackage`
    // takes over with *its* recipe: file layout, dependencies and documentation
    // rules then come from dh instead of our generated steps. If that fails
    // (e.g. missing build dependencies), the generic path continues unchanged.
    let ok_marker = crate::core::container::OK_MARKER;
    lines.push(format!(
        r#"if [ -f /work/src/debian/control ] && [ -f /work/src/debian/rules ]; then
  echo '[pkg] in-tree Debian packaging detected - using dpkg-buildpackage' >&2
  if ( cd /work/src && dpkg-buildpackage -b -us -uc -tc >/dev/null 2>&1 ); then
    got=0
    for candidate in /work/*.deb; do
      case "$candidate" in *-dbgsym_*|*-dbg_*|*.ddeb) continue;; esac
      if dpkg-deb -c "$candidate" 2>/dev/null | grep -E 'usr/(bin|sbin|lib|lib64|libexec|games|share)/| \./opt/.*[^/]$' >/dev/null; then
        cp "$candidate" "/work/dist/$(basename "$candidate" .deb)-{target}.deb"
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
    lines.push(
        "mkdir -p /work/deb/DEBIAN /work/debian /work/deb/usr/bin /work/deb/usr/share".to_string(),
    );
    // Stage first, then resolve dependencies: `dpkg-shlibdeps` needs the
    // DEBIAN directory, otherwise it cannot resolve `$ORIGIN`.
    lines.push("cp -a /work/out/. /work/deb/".to_string());
    lines.push(
        "pkgdir=/work/deb && strip --strip-unneeded \"$pkgdir\"/usr/bin/* 2>/dev/null || true"
            .to_string(),
    );
    // Debian requires `/usr/share/doc/<package>/copyright` (Policy 12.5) and a
    // `changelog.Debian.gz` (Policy 12.7). Both are created from what the
    // project itself ships. On Debian licenses belong there and not
    // additionally under `/usr/share/licenses` (that is the Arch convention).
    let license_dir = format!("/work/deb/usr/share/licenses/{}", ctx.name);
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
rm -rf '{license_dir}'
rmdir /work/deb/usr/share/licenses 2>/dev/null || true"#,
        name = ctx.name,
        license_dir = license_dir,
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
        lines.push(super::python_repo_check_function(ctx.family));
        lines.push(format!("g2p_deps=({list})"));
        lines.push(super::python_dependency_filter_step().to_string());
        lines.push("for entry in \"${g2p_deps[@]}\"; do add_dep \"$entry\"; done".to_string());
    }
    lines.push(
        r#"# Several binaries often name the same dependency; duplicates are dropped,
# the order stays (as with the Arch path using sort -u).
# Collect library paths once: libexec, lib64 and the multiarch directories
# also contain programs and private libraries.
deps_libs=""
for dir in /work/deb/usr/bin /work/deb/usr/sbin /work/deb/usr/lib /work/deb/usr/lib64 /work/deb/usr/lib/* /work/deb/usr/libexec /work/deb/usr/games; do
  [ -d "$dir" ] && deps_libs="$deps_libs -l$dir"
done
while IFS= read -r -d '' binary; do
  # Only take the real substvar line; warnings/hints from
  # dpkg-shlibdeps are not package names.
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
done < <(find /work/deb/usr/bin /work/deb/usr/sbin /work/deb/usr/lib /work/deb/usr/lib64 /work/deb/usr/libexec /work/deb/usr/games -type f \( -perm -u+x -o -name '*.so' -o -name '*.so.*' \) -print0 2>/dev/null || true)
# Icons under hicolor/ need the icon theme package.
if [ -d /work/deb/usr/share/icons/hicolor ]; then
  case ",$depends," in
    *",hicolor-icon-theme,"*|*", hicolor-icon-theme,"*|*",hicolor-icon-theme ("*) ;;
    *) depends="${depends:+$depends, }hicolor-icon-theme" ;;
  esac
fi
# A Python CLI package needs the interpreter.
if [ -f /work/g2p_python ]; then
  case ",$depends," in
    *",python3,"*|*", python3,"*) ;;
    *) depends="${depends:+$depends, }python3" ;;
  esac
fi
# dlopen candidates are suggestions, not hard dependencies.
recommends=""
if [ -s /work/g2p_optional_deps ]; then
  while IFS= read -r pkg; do
    [ -n "$pkg" ] || continue
    # Also recognize versioned dependencies like `libc6 (>= 2.34)`.
    # dpkg-shlibdeps separates with ", ", the first entry has no leading
    # space. Both forms must count as already present.
    case ",$depends," in *",$pkg,"*|*", $pkg,"*|*",$pkg ("*|*", $pkg ("*) continue ;; esac
    case ",$recommends," in *",$pkg,"*|*", $pkg,"*) continue ;; esac
    recommends="${recommends:+$recommends, }$pkg"
  done < /work/g2p_optional_deps
fi"#.to_string(),
    );
    // dpkg expects `Installed-Size` in KiB; without the field `apt show`
    // reports a size of 0 and lintian complains that it is missing.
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
    // Configuration files under /etc belong in `conffiles` so that dpkg does
    // not overwrite them on an upgrade.
    lines.push(
        r#"if [ -d /work/deb/etc ]; then (cd /work/deb && find etc -type f | sed 's|^|/|') > /work/deb/DEBIAN/conffiles; fi"#.to_string(),
    );
    lines.push(format!(
        "fakeroot dpkg-deb --build /work/deb /work/dist/{}_{}_{}-{}.deb",
        ctx.name,
        package_version,
        ctx.arch.deb(),
        ctx.target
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
    fn prereleases_sort_below_the_final_release() {
        // `dpkg --compare-versions 0.2.0.alpha.39 gt 0.2.0` is true - the
        // alpha would block the final release. With the tilde it does not.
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
    fn package_name_and_control_carry_the_tilde() {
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
            target: "test-target",
        };
        let script = script(&ctx).join("\n");
        assert!(
            script.contains("example-app_0.2.0~alpha.39_amd64-test-target.deb"),
            "{script}"
        );
        assert!(!script.contains("example-app_0.2.0.alpha.39_amd64-test-target.deb"));
        assert!(script.contains("Version: 0.2.0~alpha.39"));
        assert!(script.contains("DEBIAN/conffiles"), "{script}");
    }

    #[test]
    fn own_debian_directory_uses_dpkg_buildpackage() {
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
            target: "test-target",
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains("[ -f /work/src/debian/control ]"));
        assert!(script.contains("dpkg-buildpackage -b -us -uc -tc"));
        assert!(script.contains("in-tree packaging failed - using the generated build"));
        assert!(script.contains(
            "cp \"$candidate\" \"/work/dist/$(basename \"$candidate\" .deb)-test-target.deb\""
        ));
        assert!(script.contains("*-dbgsym_*|*-dbg_*|*.ddeb"));
    }

    #[test]
    fn control_contains_dynamic_depends() {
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
            target: "test-target",
            description: "Test package",
            license: "MIT",
            url: "https://example.invalid",
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains("Source: repo"));
        assert!(script.contains("dpkg-shlibdeps -O"));
        // A CMake-installed library often has mode 644, so the executable bit
        // alone would hide its own dependencies from dpkg-shlibdeps.
        assert!(script.contains("-name '*.so'"), "{script}");
        assert!(script.contains("-name '*.so.*'"), "{script}");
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
    fn cargo_install_step_respects_cargo_target_dir() {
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
            target: "test-target",
            description: "Test package",
            license: "MIT",
            url: "https://example.invalid",
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains("${CARGO_TARGET_DIR:-target}/release"));
        assert!(script.contains("[ -d \"$directory\" ] || continue"));
    }

    /// Recorded output of `dpkg-shlibdeps -O` for the two binaries of a real
    /// package: both link against libc and libgcc, `libc6` comes first each
    /// time. Without the form `", x,"` in the check, `libgcc-s1` ended up
    /// twice in the `Depends` field.
    #[test]
    fn shlibdeps_duplicates_are_not_doubled() {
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

    /// `dpkg-shlibdeps` runs once per ELF file, so the same library arrives
    /// with several version floors. Only the highest may remain, and it keeps
    /// the position of the first entry.
    #[test]
    fn shlibdeps_version_floors_are_merged_to_the_highest() {
        let entries = [
            "libc6 (>= 2.38)",
            "libgcc-s1 (>= 4.2)",
            "libc6 (>= 2.14)",
            "libc6 (>= 2.39)",
        ];
        let quoted: Vec<String> = entries.iter().map(|entry| format!("'{}'", entry)).collect();
        let program = format!(
            "depends=\"\"\n{}\nfor entry in {}; do add_dep \"$entry\"; done\nprintf '%s' \"$depends\"",
            super::ADD_DEP,
            quoted.join(" ")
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

    /// The caller sets `IFS=,` around its own loop and restores it afterwards.
    /// A helper that leaves its own `IFS` behind breaks the next command that
    /// relies on word splitting - in a real build that made `dpkg-shlibdeps`
    /// receive one concatenated `-l` argument.
    #[test]
    fn add_dep_keeps_the_callers_ifs() {
        let program = format!(
            "depends=\"\"\n{}\nbefore=\"$IFS\"\nadd_dep 'libc6 (>= 2.39)'\n[ \"$IFS\" = \"$before\" ] && printf 'ifs-ok'",
            super::ADD_DEP
        );
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(&program)
            .output()
            .expect("bash");
        assert!(out.status.success(), "{program}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ifs-ok", "{program}");
    }

    /// The generated packaging must use the same function, otherwise the test
    /// checks a copy of the logic instead of the code.
    #[test]
    fn packaging_uses_add_dep_for_shlibdeps_and_runtime_deps() {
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
            target: "test-target",
            description: "Example application",
            license: "MIT",
            url: "https://example.invalid/app",
        };
        let script = script(&ctx).join("\n");
        assert!(script.contains(super::ADD_DEP), "{script}");
        assert!(script.contains("do add_dep \"$entry\"; done"), "{script}");
        assert!(!script.contains("*\",$entry,\"*) ;;"), "{script}");
    }

    /// Debian requires `copyright` and `changelog.Debian.gz` in the docs
    /// directory (Policy 12.5/12.7) as well as `Installed-Size` in the control
    /// field. A `/usr/share/licenses/<package>` is an Arch convention and is
    /// not staged additionally here.
    #[test]
    fn debian_package_carries_copyright_changelog_and_installed_size() {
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
            target: "test-target",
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
        // License texts go into copyright, not as a copy into the archive.
        assert!(script.contains("LICENSE*") && script.contains("THIRD-PARTY*"));
        assert!(
            script.contains("Installed-Size: ${installed_size:-0}"),
            "{script}"
        );
        assert!(
            script.contains("rm -rf '/work/deb/usr/share/licenses/example-app'"),
            "{script}"
        );
    }
}
