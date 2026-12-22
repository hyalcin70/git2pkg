//! Fedora/RHEL/openSUSE: `.rpm` with AutoReqProv and a clean file list.

use super::{line_echo, metadata_line, PackageContext};

pub fn script(ctx: &PackageContext<'_>) -> Vec<String> {
    // RPM also sorts `~` before the final release (rpm >= 4.10).
    let package_version = super::tilde_version(ctx.version);
    let target = ctx.target;
    let mut lines = vec![line_echo("[pkg] building RPM package")];
    // If the project ships its own `.spec`, `rpmbuild` takes over with this
    // recipe: file lists, dependencies (AutoReqProv) and docs then come from
    // the project instead of our generated specification.
    lines.push(format!(
        r#"if ls /work/src/*.spec >/dev/null 2>&1; then
  echo '[pkg] in-tree RPM spec detected - using rpmbuild with the project spec' >&2
  spec=$(find /work/src -maxdepth 1 -name '*.spec' -print -quit 2>/dev/null)
  topdir=/work/rpmbuild
  mkdir -p "$topdir"/{{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}}
  if ( cd /work/src && QA_RPATHS=0x0001 rpmbuild -bb --define "_topdir $topdir" "$spec" ) >/dev/null 2>&1; then
  got=0
  for rpm_file in $(find "$topdir/RPMS" -type f -name '*.rpm' 2>/dev/null | sort); do
    case "$rpm_file" in *-debuginfo-*|*-debugsource-*|*-dbgsym-*) continue;; esac
    if rpm -qlp "$rpm_file" 2>/dev/null | grep -E '^/(opt|usr/(bin|sbin|lib|lib64|libexec|games|share))/' >/dev/null; then
      cp "$rpm_file" "/work/dist/$(basename "$rpm_file" .rpm)-{target}.rpm"
      echo "[pkg] native package: $(basename "$rpm_file")" >&2
      got=1
    fi
  done
  if [ "$got" = 1 ]; then
    echo '{ok_marker}'
    exit 0
  fi
  fi
  echo '[pkg] in-tree spec failed - using the generated spec' >&2
fi"#,
        ok_marker = crate::core::container::OK_MARKER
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
    if !ctx.optional_deps.is_empty() {
        let list = ctx
            .optional_deps
            .iter()
            .map(|dep| format!("\"{dep}\""))
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(format!("printf '%s\\n' {list} >> /work/g2p_optional_deps"));
    }
    lines.push("mkdir -p /root/rpmbuild/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}".to_string());
    lines.push(
        r#"# %include is read while rpmbuild parses the spec, before %install runs.
# Build the config list from the already staged tree so it exists in time.
: > /tmp/package-config.list
if [ -d /work/out/etc ]; then
  (cd /work/out && find etc -type f | sed 's|^|/|') | while IFS= read -r path; do
    printf '%%config(noreplace) "%s"\n' "$path"
  done >> /tmp/package-config.list
fi"#
        .to_string(),
    );
    lines.push(format!(
        "cat > /root/rpmbuild/SPECS/{name}.spec <<'SPEC_EOF'\n%define debug_package %{{nil}}\n%global _python_bytecompile_extra 0\n%global __brp_python_bytecompile %{{nil}}\nName: {name}\nVersion: {version}\nRelease: 1\nSummary: {description}\nLicense: {license}\nURL: {url}\nBuildArch: {arch}\nAutoReqProv: yes\n%description\n{description}\n%install\nmkdir -p %{{buildroot}}/usr/bin %{{buildroot}}/usr/lib %{{buildroot}}/usr/share\ncp -a /work/out/. %{{buildroot}}/\nfor dir in usr/bin usr/sbin usr/lib usr/lib64 usr/libexec; do\n  [ -d \"%{{buildroot}}/$dir\" ] || continue\n  find \"%{{buildroot}}/$dir\" -type f \\( -perm -u+x -o -name '*.so' -o -name '*.so.*' \\) -exec strip --strip-unneeded -- {{}} + 2>/dev/null || true\ndone\nfind %{{buildroot}} -name '*.la' -delete\nfind %{{buildroot}} -path '*dist-info/RECORD' -delete\n[ -x /usr/lib/rpm/brp-compress ] && /usr/lib/rpm/brp-compress || true\n(cd %{{buildroot}} && find . \\( -type f -o -type l \\) | sed 's|^\\.||') > /tmp/package-paths.list\n: > /tmp/package-files.list\nwhile IFS= read -r path; do\ncase \"$path\" in\n*dist-info/RECORD) continue ;;\n/etc/*) printf '%%config(noreplace) \"%s\"\\n' \"$path\" >> /tmp/package-config.list ;;\n*) printf '\"%s\"\\n' \"$path\" >> /tmp/package-files.list ;;\nesac\ndone < /tmp/package-paths.list\n%files -f /tmp/package-files.list\n%include /tmp/package-config.list\n%defattr(-,root,root,-)\nSPEC_EOF",
        name = ctx.name,
        version = package_version,
        description = metadata_line(ctx.description),
        license = metadata_line(ctx.license),
        url = metadata_line(ctx.url),
        arch = ctx.arch.rpm(),
    ));
    // Icons under hicolor/ need the icon theme package; dlopen matches are
    // only recommended. The spec is generated after staging, so the directory
    // check is up to date.
    lines.push(
        r#": > /tmp/g2p-extra
if [ -d /work/out/usr/share/icons/hicolor ]; then echo 'Requires: hicolor-icon-theme' >> /tmp/g2p-extra; fi
if [ -f /work/g2p_python ]; then echo 'Requires: python3' >> /tmp/g2p-extra; fi
# Weak dependencies exist only from RPM 4.12 on. Older targets keep
# building without adopting the suggestion.
if rpm --querytags 2>/dev/null | awk '$0 == "RECOMMENDS" { found = 1 } END { exit(found ? 0 : 1) }'; then
  if [ -s /work/g2p_optional_deps ]; then
    while IFS= read -r pkg; do
      [ -n "$pkg" ] || continue
      case "$pkg" in *[!A-Za-z0-9._+-]*) continue ;; esac
      echo "Recommends: $pkg" >> /tmp/g2p-extra
    done < /work/g2p_optional_deps
  fi
fi"#.to_string()
    );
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
        lines.push(
            "for dep in \"${g2p_deps[@]}\"; do echo \"Requires: $dep\" >> /tmp/g2p-extra; done"
                .to_string(),
        );
    }
    lines.push(format!(
        "sed -i '/^AutoReqProv: yes$/r /tmp/g2p-extra' /root/rpmbuild/SPECS/{}.spec",
        ctx.name
    ));
    lines.push(format!(
        "QA_RPATHS=0x0001 rpmbuild -bb --clean --define \"_topdir /root/rpmbuild\" /root/rpmbuild/SPECS/{}.spec",
        ctx.name
    ));
    let copy_line = format!(
        "  cp \"$rpm_file\" \"/work/dist/$(basename \"$rpm_file\" .rpm)-{}.rpm\"",
        ctx.target
    );
    lines.push(
        [
            "got=0",
            "for rpm_file in $(find /root/rpmbuild/RPMS /usr/src/packages/RPMS -type f -name \"*.rpm\" 2>/dev/null | sort); do",
            "  case \"$rpm_file\" in *-debuginfo-*|*-debugsource-*|*-dbgsym-*) continue;; esac",
            &copy_line,
            "  got=1",
            "done",
            "if [ \"$got\" = 0 ]; then",
            "  echo \"[pkg] no RPM file found\" >&2",
            "  find /root/rpmbuild/RPMS /usr/src/packages/RPMS -maxdepth 3 -print 2>/dev/null || true",
            "  exit 1",
            "fi",
        ]
        .join("\n"),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::container::BuildStrategy;
    use crate::core::distro::DistroFamily;
    use crate::core::packaging::PackageArch;

    #[test]
    fn own_spec_uses_rpmbuild() {
        let ctx = PackageContext {
            name: "example-app",
            version: "1.0.0",
            family: &crate::core::distro::DistroFamily::Fedora,
            strategy: crate::core::container::BuildStrategy::Default,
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
        assert!(script.contains("[pkg] in-tree RPM spec detected"));
        assert!(script.contains("rpmbuild -bb --define \"_topdir $topdir\""));
        assert!(script.contains("in-tree spec failed - using the generated spec"));
        assert!(script.contains("rpm -qlp"));
    }

    #[test]
    fn spec_contains_autoreqprov_and_defattr() {
        for family in [DistroFamily::Fedora, DistroFamily::Suse] {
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
            assert!(script.contains("AutoReqProv: yes"));
            assert!(script.contains("QA_RPATHS=0x0001"));
            assert!(script.contains("brp-compress"));
            assert!(script.contains("%defattr(-,root,root,-)"));
            assert!(script.contains("%files -f /tmp/package-files.list"));
            assert!(script.contains("*dist-info/RECORD) continue"), "{script}");
            assert!(script.contains("__brp_python_bytecompile"), "{script}");
            assert!(script.contains("--strip-unneeded"));
            // Libraries need the same treatment: openSUSE __os_install_post
            // has no brp-strip, Fedora does.
            assert!(script.contains("usr/bin usr/sbin usr/lib usr/lib64 usr/libexec"));
            assert!(script.contains("-name '*.so'"));
            assert!(script.contains("> /tmp/package-files.list"));
            // /etc files are preserved on upgrades.
            assert!(script.contains("%config(noreplace)"), "{script}");
            assert!(script.contains("hicolor-icon-theme"), "{script}");
            assert!(script.contains("g2p_python"), "{script}");
            assert!(script.contains("Recommends: $pkg"), "{script}");
            assert!(script.contains("g2p_optional_deps"), "{script}");
        }
    }

    #[test]
    fn cargo_install_step_respects_cargo_target_dir() {
        let family = DistroFamily::Fedora;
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

    #[test]
    fn rpm_script_sets_topdir_and_finds_rpm() {
        for family in [DistroFamily::Fedora, DistroFamily::Suse] {
            let ctx = PackageContext {
                name: "sample-tool",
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
            assert!(script
                .contains("mkdir -p /root/rpmbuild/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}"));
            assert!(script.contains("--define \"_topdir /root/rpmbuild\""));
            assert!(script.contains("for rpm_file in $(find /root/rpmbuild/RPMS"));
            assert!(script.contains("*-debuginfo-*"));
            assert!(script.contains(
                "cp \"$rpm_file\" \"/work/dist/$(basename \"$rpm_file\" .rpm)-test-target.rpm\""
            ));
            assert!(script.contains("-test-target.rpm"), "{script}");
            assert!(
                script.contains("%include /tmp/package-config.list"),
                "{script}"
            );
            assert!(script.contains(">> /tmp/package-config.list"), "{script}");
            assert!(!script.contains("cp \"$HOME\"/rpmbuild/RPMS/*/*.rpm"));
        }
    }
}
