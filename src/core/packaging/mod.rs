//! Package creation per distribution, separate from the container orchestration.
//!
//! `container.rs` builds and stages into `$pkgdir`; this module packs that into
//! `.pkg.tar.zst`, `.deb` or `.rpm` and then verifies the content.

pub mod arch;
pub mod debian;
pub mod rpm;
pub mod verify;

use crate::core::container::BuildStrategy;
use crate::core::distro::DistroFamily;

/// Filename-safe label for a target image. `ubuntu:24.04` becomes
/// `ubuntu-24.04`; `opensuse/tumbleweed` becomes `opensuse-tumbleweed`.
pub fn target_slug(image: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in image.trim().chars() {
        let keep = ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-';
        if keep {
            slug.push(ch);
            last_dash = ch == '-';
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        "target".to_string()
    } else {
        slug
    }
}

/// Shell function that reports whether the configured distribution
/// repositories provide a package. Output of `dnf` and `zypper` is captured
/// first: a pipe that closes early would abort the step under `pipefail`.
pub fn python_repo_check_function(family: &DistroFamily) -> String {
    // `g2p_repo_resolve` prints the package to install. Arch, Debian and
    // Fedora use the name as given; openSUSE versions its Python packages
    // (`python313-PyYAML`), so `python3-PyYAML` is resolved to the available
    // version instead of being dropped.
    let exact = r#"g2p_repo_resolve() { if g2p_repo_has "$1"; then printf '%s\n' "$1"; fi; }"#;
    match family {
        DistroFamily::Arch => format!(
            r#"g2p_repo_has() {{ pacman -Si "$1" >/dev/null 2>&1; }}
{exact}"#
        ),
        DistroFamily::Debian => format!(
            r#"g2p_apt_lists() {{
  if [ -z "$(ls -A /var/lib/apt/lists 2>/dev/null)" ]; then
    apt-get update -y >/dev/null 2>&1 || true
  fi
}}
g2p_repo_has() {{ g2p_apt_lists; apt-cache show "$1" >/dev/null 2>&1; }}
{exact}"#
        ),
        DistroFamily::Fedora => format!(
            r#"g2p_repo_has() {{ local out; out=$(dnf -q repoquery --qf '%{{name}}\n' "$1" 2>/dev/null || repoquery -q "$1" 2>/dev/null); [ -n "$out" ]; }}
{exact}"#
        ),
        DistroFamily::Suse => r#"g2p_repo_has() { local out; out=$(zypper --non-interactive --xmlout search --match-exact --type package "$1" 2>/dev/null); case "$out" in *'<solvable'*) return 0;; esac; return 1; }
g2p_repo_resolve() {
  if g2p_repo_has "$1"; then printf '%s\n' "$1"; return 0; fi
  local suffix line out pkg rest
  case "$1" in
    python3-*) suffix=${1#python3-} ;;
    python-*) suffix=${1#python-} ;;
    *) return 1 ;;
  esac
  out=$(zypper --non-interactive search --provides "python3dist($suffix)" 2>/dev/null)
  while IFS= read -r line; do
    if [[ $line =~ \|[[:space:]]*(python3[0-9]+-[^ |]+)[[:space:]]*\| ]]; then printf '%s\n' "${BASH_REMATCH[1]}"; return 0; fi
  done <<< "$out"
  out=$(zypper --non-interactive search --type package "$suffix" 2>/dev/null)
  while IFS= read -r line; do
    if [[ $line =~ \|[[:space:]]*(python3[0-9]+-([^ |]+))[[:space:]]*\| ]]; then
      pkg=${BASH_REMATCH[1]}; rest=${BASH_REMATCH[2]}
      if [[ ${rest,,} == ${suffix,,} ]]; then printf '%s\n' "$pkg"; return 0; fi
    fi
  done <<< "$out"
  return 1
}
"#
        .to_string(),
        DistroFamily::Unknown => "g2p_repo_has() { return 1; }\ng2p_repo_resolve() { return 1; }".to_string(),
    }
}

/// Filters `g2p_deps` in place: Python packages the repositories do not
/// provide are dropped and named in `g2p_python_missing`, followed by one log
/// line. A missing `python-*` package must not make the installer fail.
pub fn python_dependency_filter_step() -> &'static str {
    r#"g2p_python_missing=""
g2p_kept=()
for dep in "${g2p_deps[@]}"; do
  case "$dep" in
    python-*|python3-*)
      if resolved=$(g2p_repo_resolve "$dep") && [ -n "$resolved" ]; then g2p_kept+=("$resolved"); else g2p_python_missing="$g2p_python_missing $dep"; fi ;;
    *)
      g2p_kept+=("$dep") ;;
  esac
done
g2p_deps=("${g2p_kept[@]}")
if [ -n "$g2p_python_missing" ]; then
  echo "[python] skipped unavailable distro dependencies:$g2p_python_missing" >&2
fi"#
}

/// Host/container architecture, detected dynamically instead of hardcoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageArch {
    Amd64,
    Arm64,
    Other(String),
}

impl PackageArch {
    pub fn detect() -> Self {
        match std::env::consts::ARCH {
            "x86_64" | "amd64" => Self::Amd64,
            "aarch64" | "arm64" => Self::Arm64,
            other => Self::Other(other.to_string()),
        }
    }

    /// Only 64-bit targets are supported.
    pub fn is_supported(&self) -> bool {
        matches!(self, Self::Amd64 | Self::Arm64)
    }

    /// Label of the unsupported architecture (used in the message).
    pub fn unsupported_label(&self) -> String {
        match self {
            Self::Amd64 => "x86_64".to_string(),
            Self::Arm64 => "aarch64".to_string(),
            Self::Other(value) => value.clone(),
        }
    }

    pub fn deb(&self) -> String {
        match self {
            Self::Amd64 => "amd64".to_string(),
            Self::Arm64 => "arm64".to_string(),
            Self::Other(value) => value.clone(),
        }
    }

    pub fn rpm(&self) -> String {
        match self {
            Self::Amd64 => "x86_64".to_string(),
            Self::Arm64 => "aarch64".to_string(),
            Self::Other(value) => value.clone(),
        }
    }

    pub fn arch(&self) -> String {
        self.rpm()
    }
}

/// Everything the package scripts need - without project-specific cases.
pub struct PackageContext<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub description: &'a str,
    pub license: &'a str,
    pub url: &'a str,
    pub family: &'a DistroFamily,
    /// Sanitized target image, for example `debian-13` or `ubuntu-24.04`.
    /// It keeps artifacts of different releases apart.
    pub target: &'a str,
    pub strategy: BuildStrategy,
    pub has_pkgbuild: bool,
    pub arch: PackageArch,
    pub build_step: &'a str,
    pub install_step: &'a str,
    pub asset_step: &'a str,
    /// Hard runtime dependencies from the Python project.
    pub runtime_deps: &'a [String],
    /// Optional/heavy runtime dependencies (weak dependencies).
    pub optional_deps: &'a [String],
}

/// Remove debug symbols from the staged programs and libraries.
///
/// Every format ships from this tree, so one step covers Arch, Debian and RPM.
/// A missing `strip` leaves the files untouched instead of failing the build.
pub fn strip_payload_step() -> &'static str {
    r#"for dir in usr/bin usr/sbin usr/lib usr/lib64 usr/libexec; do
  [ -d "$pkgdir/$dir" ] || continue
  find "$pkgdir/$dir" -type f \( -perm -u+x -o -name '*.so' -o -name '*.so.*' \) -exec strip --strip-unneeded -- {} + 2>/dev/null || true
done"#
}

/// Looks for libraries that are only loaded via `dlopen`. This is a
/// heuristic: `readelf` does not see them. Therefore matches are only ever
/// suggested as an **optional** dependency, never as `Depends`.
///
/// The list ends up in `/work/g2p_optional_deps` (outside the staging tree)
/// and is read by the backends.
pub fn dlopen_optional_step() -> &'static str {
    r#"# Only complete sonames from ELF files. A match in
# documentation or a script must not produce a dependency.
: > /work/g2p_optional_deps
# Own libraries are not external dependencies. Without this filter
# a package with libzstd.so.1 would also recommend the system package.
provided_libs=$(find /work/out/usr/lib /work/out/usr/lib64 -maxdepth 2 \( -type f -o -type l \) -printf '%f\n' 2>/dev/null || true)
if command -v strings >/dev/null 2>&1; then
  raw=/work/g2p_strings
  needed=/work/g2p_needed
  : > "$raw"
  : > "$needed"
  for dir in /work/out/usr/bin /work/out/usr/lib /work/out/usr/lib64 /work/out/usr/libexec; do
    [ -d "$dir" ] || continue
    find "$dir" -type f -print0 2>/dev/null | while IFS= read -r -d '' file; do
      magic=$(head -c 4 "$file" 2>/dev/null | od -An -tx1 | tr -d ' \n')
      [ "$magic" = "7f454c46" ] || continue
      strings -a -n 6 "$file" 2>/dev/null || true
      # Sonames that the binary links itself also appear in `strings`.
      # Without this list, `libc.so.6` becomes a recommendation for glibc.
      if command -v readelf >/dev/null 2>&1; then
        readelf -d "$file" 2>/dev/null | awk '/\(NEEDED\)/ { gsub(/[\[\]]/, "", $NF); print $NF }' >> "$needed" || true
      fi
    done
  done > "$raw"
  # Only real runtime sonames: a soname carries its version (`libfoo.so.1`).
  # The unversioned name (`libfoo.so`) belongs to the development package or is
  # shipped by foreign packages - so a single string became
  # `Recommends: julia` for a CAD program. Additionally everything that the
  # package already links hard is dropped.
  candidates=$(grep -E '^lib[A-Za-z0-9._+-]+\.so\.[0-9]+(\.[0-9]+)*$' "$raw" 2>/dev/null | sort -u | grep -vxF -f "$needed" || true)
  manager=""
  if command -v pacman >/dev/null 2>&1; then manager=pacman
  elif command -v apt-get >/dev/null 2>&1; then manager=apt
  elif command -v dnf >/dev/null 2>&1; then manager=dnf
  elif command -v zypper >/dev/null 2>&1; then manager=zypper
  fi
  # 32-bit compatibility packages (libc6-i386) provide the same sonames under
  # /lib32 and appear in `dpkg -S` as in `apt-file` before the 64-bit variant.
  # For the supported 64-bit targets they are wrong.
  g2p_is_32bit() {
    case "$1" in
      */lib32/*|*/i386-linux-gnu/*|*/i686-linux-gnu/*) return 0 ;;
    esac
    case "${1%%:*}" in
      *-i386|*-i686|lib32-*) return 0 ;;
    esac
    return 1
  }
  # zypper offers no reliable file-to-package lookup; there it stays
  # with the hard dependencies.
  if [ -n "$manager" ] && [ "$manager" != zypper ]; then
    if [ "$manager" = pacman ]; then
      pacman -Fq libc.so.6 >/dev/null 2>&1 || pacman -Fy --noconfirm >/dev/null 2>&1 || true
    fi
    # `apt-file` is only fetched when `dpkg -S` does not know a soname:
    # that affects exactly the libraries loaded only at runtime
    # and therefore not installed in the container at all.
    aptfile_tried=""
    for soname in $candidates; do
      # A file or symlink with this soname is already in the package.
      if [ -n "$provided_libs" ] && printf '%s\n' "$provided_libs" | awk -v s="$soname" '$0 == s || index($0, s ".") == 1 { found = 1 } END { exit(found ? 0 : 1) }'; then
        continue
      fi
      pkg=""
      case "$manager" in
        pacman)
          owners=$(pacman -Fq "$soname" 2>/dev/null || true)
          # `multilib` provides the same soname as a 32-bit package and often
          # comes first in the output. For the supported 64-bit targets
          # that is wrong.
          pkg=$(printf '%s\n' "$owners" | awk '!/^multilib\// && !/\/lib32-/ && NF && !found { print; found = 1 }')
          pkg=${pkg##*/}
          case "$pkg" in lib32-*) pkg="" ;; esac
          ;;
        apt)
          # `dpkg -S` only knows installed files and names the
          # 32-bit package before the 64-bit variant.
          pkg=""
          while IFS= read -r line; do
            [ -n "$line" ] || continue
            if g2p_is_32bit "$line"; then continue; fi
            pkg=${line%%:*}
            break
          done <<< "$(dpkg -S "*/$soname" 2>/dev/null || true)"
          if [ -z "$pkg" ] && [ -z "$aptfile_tried" ]; then
            aptfile_tried=1
            command -v apt-file >/dev/null 2>&1 || timeout 300 apt-get install -y -qq apt-file >/dev/null 2>&1 || true
            if command -v apt-file >/dev/null 2>&1 && ! timeout 300 apt-file update >/dev/null 2>&1; then
              echo "[warn] apt-file update failed - optional dependencies for this target stay incomplete" >&2
            fi
          fi
          if [ -z "$pkg" ] && command -v apt-file >/dev/null 2>&1; then
            owners=$(apt-file search "$soname" 2>/dev/null || true)
            # Several packages can contain the same file name (e.g. a
            # compatibility layer under a subdirectory). The shortest
            # path is the distribution's canonical library.
            best=""
            best_depth=99
            while IFS= read -r line; do
              case "$line" in
                */"$soname") ;;
                *) continue ;;
              esac
              path=${line#*: }
              if g2p_is_32bit "$line"; then continue; fi
              depth=$(printf '%s\n' "$path" | awk -F/ '{ print NF }')
              if [ "${depth:-99}" -lt "$best_depth" ]; then
                best=${line%%:*}
                best_depth=$depth
              fi
            done <<< "$owners"
            pkg=$best
          fi
          ;;
        dnf)
          arch=$(uname -m)
          pkg=$(dnf -q repoquery --whatprovides "*/$soname" --qf '%{name}|%{arch}\n' 2>/dev/null | awk -F'|' -v a="$arch" '$2 == a && !found { print $1; found = 1 }' || true)
          ;;
      esac
      case "$pkg" in
        ""|*[!A-Za-z0-9._+-]*) continue ;;
        # A dlopen candidate is a runtime library; development packages
        # do not belong in an optional runtime dependency.
        *-dev|*-devel) continue ;;
      esac
      printf '%s\n' "$pkg" >> /work/g2p_optional_deps
    done
    sort -u -o /work/g2p_optional_deps /work/g2p_optional_deps 2>/dev/null || true
  fi
  rm -f "$raw"
fi
if [ -s /work/g2p_optional_deps ]; then
  echo "[pkg] dlopen candidates: $(tr '\n' ' ' < /work/g2p_optional_deps)" >&2
fi"#
}

/// Points out library paths from the build directory.
///
/// Superbuilds often give their binaries a RUNPATH into the build tree
/// (`/work/deps-install/lib`). The package is then built without errors but
/// does not start on another machine because that path does not exist there.
/// The warning helps to spot the cause without aborting the build.
pub fn build_path_warning_step() -> &'static str {
    r#"if command -v readelf >/dev/null 2>&1; then
  # Read line by line: `for f in $(find ...)` splits paths with spaces.
  while IFS= read -r f; do
    rp=$(readelf -d "$f" 2>/dev/null | sed -n 's/.*R\(UN\)\?PATH.*\[\(.*\)\].*/\2/p' | awk 'NR == 1' || true)
    [ -n "$rp" ] || continue
    case "$rp" in
      *"/work/"*) echo "[warn] $f keeps a build-tree RUNPATH ($rp) - the installed program may not start" >&2 ;;
    esac
    if command -v ldd >/dev/null 2>&1; then
      # `ldd` exits non-zero when a library is missing, and `grep` exits 1
      # when nothing matches; both are normal here and must not abort the build.
      missing=$(ldd "$f" 2>/dev/null | grep 'not found' | awk 'NR <= 3' || true)
      [ -n "$missing" ] && echo "[warn] $f cannot resolve: $(echo "$missing" | tr '\n' ' ')" >&2
    fi
  done < <(find "$pkgdir" -type f -perm -u+x 2>/dev/null || true)
fi"#
}

/// Sanitized metadata for package manifests. Removes characters that would be
/// interpreted by shells, RPM macros or heredocs.
pub fn metadata_line(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !matches!(ch, '\n' | '\r' | '\'' | '"' | '`' | '$' | '\\' | '%'))
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn line_echo(text: &str) -> String {
    format!("echo '{}'", text.replace('\'', "'\\''"))
}

/// Markers that must sort a version below the final release.
/// Prerelease markers. This list applies to all package formats and
/// to version selection during cloning - two separate lists were the
/// cause of `dev` and `nightly` being known in only one place.
pub const PRERELEASE_MARKERS: [&str; 6] = ["alpha", "beta", "rc", "pre", "dev", "nightly"];

/// Splits a version at its first prerelease marker:
/// `0.2.0.alpha.39` becomes `("0.2.0", "alpha.39")`.
///
/// Without this split, `0.2.0.alpha.39` counts as **newer** than `0.2.0`
/// for `dpkg`, `rpm` and `pacman`, and a later release would be a downgrade.
pub fn split_prerelease(version: &str) -> Option<(&str, &str)> {
    let lower = version.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut cut: Option<usize> = None;
    for marker in PRERELEASE_MARKERS {
        let mut from = 0;
        while let Some(index) = lower[from..].find(marker) {
            let start = from + index;
            let end = start + marker.len();
            let ends_ok = end == bytes.len() || bytes[end] == b'.' || bytes[end].is_ascii_digit();
            // `1.2.0.beta1` and `1.2.0beta1` are both prereleases.
            let boundary =
                start > 0 && (bytes[start - 1] == b'.' || bytes[start - 1].is_ascii_digit());
            if boundary && ends_ok {
                cut = Some(cut.map_or(start, |current: usize| current.min(start)));
                break;
            }
            from = end;
        }
    }
    let start = cut?;
    let core_end = if start > 0 && bytes[start - 1] == b'.' {
        start - 1
    } else {
        start
    };
    Some((&version[..core_end], &version[start..]))
}

/// Package version for Debian and RPM: the tilde sorts prereleases
/// below the final release (`0.2.0~alpha.39 < 0.2.0`).
pub fn tilde_version(version: &str) -> String {
    match split_prerelease(version) {
        Some((core, rest)) => format!("{core}~{rest}"),
        None => version.to_string(),
    }
}

/// Package version for Arch: the marker is appended directly to the final
/// version (`0.2.0alpha.39`), because `pacman` rates `alpha`/`beta`/`rc`/`pre`
/// as earlier there. With a dot in between the package counts as newer.
pub fn arch_version(version: &str) -> String {
    let text = match split_prerelease(version) {
        Some((core, rest)) => format!("{core}{rest}"),
        None => version.to_string(),
    };
    text.replace('-', "_")
}

/// Runs a composite shell step fail-fast. `set -e` alone does not abort a
/// script on an error inside an `&&` chain; therefore the status of the whole
/// chain is checked explicitly.
pub fn run_step(command: &str) -> String {
    format!("if ! ( {command} ); then echo '[build] step failed - aborting' >&2; exit 1; fi")
}

/// Python program that prints one `<installed>\t<built>` line per binary the
/// packaging manifest names under `/usr/bin`. A packaging script that installs
/// a different built binary to that path wins - a project may ship a small
/// launcher instead of a second, nearly identical engine binary. Without a
/// manifest nothing is printed and the previous workspace build stays.
const MANIFEST_BIN_MAP_PY: &str = r##"
import glob, os, re, sys

names = []
for manifest in ("packaging/linux/nfpm.yaml", "nfpm.yaml", "packaging/nfpm.yaml"):
    if not os.path.isfile(manifest):
        continue
    with open(manifest, encoding="utf-8", errors="replace") as handle:
        text = handle.read()
    for line in text.splitlines():
        match = re.search(r"src:\s*.*?/usr/bin/([A-Za-z0-9._+-]+)", line)
        if match and match.group(1) not in names:
            names.append(match.group(1))
    if names:
        break
if not names:
    sys.exit(0)

mapping = {}
scripts = sorted(glob.glob("packaging/*/package.sh")) + ["packaging/package.sh"]
for script in scripts:
    if not os.path.isfile(script):
        continue
    try:
        with open(script, encoding="utf-8", errors="replace") as handle:
            text = handle.read()
    except OSError:
        continue
    for line in text.splitlines():
        if line.lstrip().startswith("#"):
            continue
        tokens = [first or second for first, second in re.findall(r'"([^"]*)"|\'([^\']*)\'', line)]
        target = [token for token in tokens if re.search(r"/usr/bin/[A-Za-z0-9._+-]+$", token)]
        source = [token for token in tokens
                  if re.search(r"\$\{?(?:BIN|CARGO_TARGET_DIR)\}?/[A-Za-z0-9._+/-]*[A-Za-z0-9._+-]$", token)]
        if len(target) != 1 or not source:
            continue
        installed = os.path.basename(target[0])
        built = os.path.basename(source[-1])
        if installed and built:
            mapping[installed] = built

for name in names:
    print(name + "\t" + mapping.get(name, name))
"##;

/// Shell function around [`MANIFEST_BIN_MAP_PY`]; both the build and the staging
/// step call it so they agree on which binary belongs to which installed name.
fn manifest_bin_map_step() -> String {
    format!(
        r#"# "<installed>\t<built>" for every binary the packaging manifest names.
manifest_bin_map() {{
  python3 - <<'PY'
{program}
PY
}}
"#,
        program = MANIFEST_BIN_MAP_PY
    )
}

/// Cargo build: preferably builds only the binaries from the project packaging
/// manifest (`nfpm`). Without a manifest the previous workspace build stays.
/// When the project's own packaging script installs a different built binary
/// under a manifest name, that binary is built instead.
pub fn cargo_build_step() -> String {
    let mut script = manifest_bin_map_step();
    script.push_str(r#"mkdir -p /work/dist "${CARGO_TARGET_DIR:-target}/release"
# Upstream bootstrap projects (Rust compiler & relatives) ship their own
# build system in the repository root (`x.py` + `src/bootstrap`). They are
# not a normal Cargo project: a `cargo build` fails there on nightly
# features and a missing bootstrap configuration.
if [ -f x.py ] && [ -d src/bootstrap ]; then
  echo '[build] upstream bootstrap detected (x.py) - using the project build system' >&2
  if [ ! -f bootstrap.toml ] && [ ! -f config.toml ]; then
    ./configure --prefix=/usr --set llvm.download-ci-llvm=true
  fi
  ./x.py build --stage "${GIT2PKG_BOOTSTRAP_STAGE:-1}" || exit 1
  exit 0
fi
bins=""
manifest=$(manifest_bin_map)
while IFS="$(printf '\t')" read -r dest_name source_name; do
  [ -n "$source_name" ] || continue
  bins="$bins $source_name"
done <<EOF
$manifest
EOF
build_failed=0
if [ -n "$bins" ]; then
  args=""
  for name in $bins; do args="$args --bin $name"; done
  echo "[build] Cargo bins from packaging manifest: $(echo $bins)"
  if ! cargo build --release $args; then
    echo "[build] selected Cargo bins failed - building the workspace" >&2
    cargo build --release || build_failed=1
  fi
else
  cargo build --release || build_failed=1
fi
# `set -e` is disabled inside the caller's error check; a failed
# `cargo build` must therefore abort explicitly, otherwise the
# install step continues without binaries.
if [ "$build_failed" -ne 0 ]; then
  echo '[build] cargo build failed - see the compiler errors above' >&2
  exit 1
fi
for directory in "${CARGO_TARGET_DIR:-target}/release" target/release /work/dist; do
  [ -d "$directory" ] || continue
  find "$directory" -maxdepth 1 -type f -executable ! -name '*.so' ! -name '*.d' ! -name '*.rlib' ! -name 'build-script-*' -exec cp {} /work/dist/ \; 2>/dev/null
done"#);
    script
}

/// Cargo staging: first selects the binaries of the package whose name matches
/// the project (via `cargo metadata`). Then the project prefix applies, and
/// finally the previous fallback to all built binaries.
pub fn cargo_install_step(project_name: &str) -> String {
    let project = project_name.replace('\'', "'\\''");
    format!(
        r#"{helper}mkdir -p "$pkgdir/usr/bin"
project='{project}'
selected=0
manifest=$(manifest_bin_map)
if [ -n "$manifest" ]; then
  echo "[pkg] packaging manifest binaries: $(printf '%s\n' "$manifest" | cut -f1 | tr '\n' ' ')"
  while IFS="$(printf '\t')" read -r dest_name source_name; do
    [ -n "$source_name" ] || continue
    # A packaging script may name a binary that this build never produces
    # (another branch of the script); the manifest name still applies then.
    for wanted in "$source_name" "$dest_name"; do
      for directory in "${{CARGO_TARGET_DIR:-target}}/release" target/release /work/dist; do
        if [ -x "$directory/$wanted" ]; then
          install -Dm755 "$directory/$wanted" "$pkgdir/usr/bin/$dest_name"
          selected=1
          break 2
        fi
      done
    done
  done <<EOF
$manifest
EOF
fi
if [ "$selected" -eq 0 ] && command -v python3 >/dev/null 2>&1; then
  bins=$(cargo metadata --no-deps --format-version 1 2>/dev/null | python3 -c '
import json, sys
name = sys.argv[1].lower()
try:
    data = json.load(sys.stdin)
except Exception:
    sys.exit(0)
for pkg in data.get("packages", []):
    if pkg.get("name", "").lower() == name:
        for target in pkg.get("targets", []):
            if "bin" in target.get("kind", []):
                print(target.get("name", ""))
' "$project" 2>/dev/null)
  if [ -n "$bins" ]; then
    echo "[pkg] Cargo package '$project' binaries: $(echo $bins)"
    for name in $bins; do
      for directory in "${{CARGO_TARGET_DIR:-target}}/release" target/release /work/dist; do
        if [ -x "$directory/$name" ]; then
          install -Dm755 "$directory/$name" "$pkgdir/usr/bin/"
          selected=1
          break
        fi
      done
    done
  fi
fi
if [ "$selected" -eq 0 ]; then
  matched=0
  for directory in "${{CARGO_TARGET_DIR:-target}}/release" target/release /work/dist; do
    [ -d "$directory" ] || continue
    while IFS= read -r -d '' binary; do
      base=$(basename "$binary")
      case "$base" in
        "$project"|"$project"-*) install -Dm755 "$binary" "$pkgdir/usr/bin/"; matched=1 ;;
      esac
    done < <(find "$directory" -maxdepth 1 -type f -executable ! -name '*.so' ! -name '*.d' ! -name '*.rlib' ! -name 'build-script-*' -print0 2>/dev/null)
  done
  [ "$matched" -eq 1 ] && selected=1
fi
if [ "$selected" -eq 0 ]; then
  for directory in "${{CARGO_TARGET_DIR:-target}}/release" target/release /work/dist; do
    [ -d "$directory" ] || continue
    while IFS= read -r -d '' binary; do
      install -Dm755 "$binary" "$pkgdir/usr/bin/"
    done < <(find "$directory" -maxdepth 1 -type f -executable ! -name '*.so' ! -name '*.d' ! -name '*.rlib' ! -name 'build-script-*' -print0 2>/dev/null)
  done
fi
if [ -z "$(find "$pkgdir/usr/bin" -maxdepth 1 -type f -print -quit 2>/dev/null)" ]; then
  echo "[pkg] no executable Cargo binaries found" >&2
  exit 1
fi"#,
        helper = manifest_bin_map_step()
    )
}

/// Upstream bootstrap install (`x.py install`): only for projects with their
/// own build system in the repository root (`x.py` + `src/bootstrap`).
/// Prepended to the Cargo install step.
pub fn bootstrap_install_guard() -> &'static str {
    r#"if [ -f x.py ] && [ -d src/bootstrap ]; then
  echo '[pkg] upstream bootstrap detected - installing via x.py' >&2
  DESTDIR="$pkgdir" ./x.py install --stage "${GIT2PKG_BOOTSTRAP_STAGE:-1}" --set install.prefix=/usr || exit 1
  exit 0
fi
"#
}

/// Generates the shell lines that pack the matching system package.
pub fn generate(ctx: &PackageContext<'_>) -> Vec<String> {
    match ctx.family {
        DistroFamily::Arch => arch::script(ctx),
        DistroFamily::Debian => debian::script(ctx),
        DistroFamily::Fedora | DistroFamily::Suse => rpm::script(ctx),
        DistroFamily::Unknown => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_slug_is_filename_safe() {
        assert_eq!(target_slug("ubuntu:24.04"), "ubuntu-24.04");
        assert_eq!(target_slug("debian:13"), "debian-13");
        assert_eq!(target_slug("opensuse/tumbleweed"), "opensuse-tumbleweed");
        assert_eq!(target_slug("archlinux:latest"), "archlinux-latest");
        assert_eq!(target_slug("  "), "target");
    }

    #[test]
    fn prereleases_sort_below_the_final_release_in_all_formats() {
        // Debian and RPM: `~` before the marker.
        assert_eq!(tilde_version("0.2.0.alpha.39"), "0.2.0~alpha.39");
        assert_eq!(tilde_version("1.2.3.beta.4"), "1.2.3~beta.4");
        assert_eq!(tilde_version("2.1.0.rc1"), "2.1.0~rc1");
        assert_eq!(tilde_version("1.0.0"), "1.0.0");
        // Arch: append the marker directly, otherwise it counts as newer.
        assert_eq!(arch_version("0.2.0.alpha.39"), "0.2.0alpha.39");
        assert_eq!(arch_version("2.1.0.rc1"), "2.1.0rc1");
        assert_eq!(arch_version("1.0.0"), "1.0.0");
        // dev and nightly are prereleases as well.
        assert_eq!(tilde_version("1.2.0.dev"), "1.2.0~dev");
        assert_eq!(tilde_version("1.2.0.nightly"), "1.2.0~nightly");
        assert_eq!(arch_version("1.2.0.dev"), "1.2.0dev");
        assert_eq!(arch_version("1.2.0.nightly"), "1.2.0nightly");
        // A name that only happens to start with a marker stays.
        assert_eq!(split_prerelease("1.2.0beta1"), Some(("1.2.0", "beta1")));
        assert_eq!(split_prerelease("2.0.0rc2"), Some(("2.0.0", "rc2")));
        assert_eq!(tilde_version("1.2.0beta1"), "1.2.0~beta1");
        assert_eq!(arch_version("2.0.0rc2"), "2.0.0rc2");
        assert_eq!(split_prerelease("1.0.0.rcs"), None);
        assert_eq!(split_prerelease("1.0.0"), None);
        assert_eq!(
            split_prerelease("1.2.3.alpha.4"),
            Some(("1.2.3", "alpha.4"))
        );
    }

    #[test]
    fn snapshot_versions_sort_in_all_formats() {
        use std::cmp::Ordering;

        fn vercmp(first: &str, second: &str) -> Option<Ordering> {
            let output = std::process::Command::new("vercmp")
                .args([first, second])
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            match String::from_utf8_lossy(&output.stdout).trim() {
                "1" => Some(Ordering::Greater),
                "-1" => Some(Ordering::Less),
                "0" => Some(Ordering::Equal),
                _ => None,
            }
        }

        fn dpkg_gt(first: &str, second: &str) -> Option<bool> {
            let output = std::process::Command::new("dpkg")
                .args(["--compare-versions", first, "gt", second])
                .status()
                .ok()?;
            Some(output.success())
        }

        let pairs = [
            ("1.0.0.r5.gabc1234", "1.0.0", Ordering::Greater),
            ("1.0.0.r5.gabc1234", "1.0.1", Ordering::Less),
            ("1.0.0.alpha.2.r5.gabc1234", "1.0.0", Ordering::Less),
            (
                "1.0.0.r100.gabc1234",
                "1.0.0.r99.gabc1234",
                Ordering::Greater,
            ),
        ];
        for (newer, older, expected) in pairs {
            let arch_newer = arch_version(newer);
            let arch_older = arch_version(older);
            if let Some(actual) = vercmp(&arch_newer, &arch_older) {
                assert_eq!(actual, expected, "{arch_newer} vs {arch_older}");
            }
            let deb_newer = tilde_version(newer);
            let deb_older = tilde_version(older);
            if let Some(greater) = dpkg_gt(&deb_newer, &deb_older) {
                assert_eq!(
                    greater,
                    expected == Ordering::Greater,
                    "{deb_newer} vs {deb_older}"
                );
            }
        }
        // The transformation must be correct even without the external tools.
        assert_eq!(arch_version("1.0.0.r5.gabc1234"), "1.0.0.r5.gabc1234");
        assert_eq!(
            tilde_version("1.0.0.alpha.2.r5.gabc1234"),
            "1.0.0~alpha.2.r5.gabc1234"
        );
    }

    #[test]
    fn build_paths_in_binaries_are_reported() {
        let step = build_path_warning_step();
        assert!(step.contains("readelf -d"), "{step}");
        assert!(step.contains("/work/"), "{step}");
        assert!(step.contains("[warn]"), "{step}");
        // `ldd` exits 1 when a library is missing; that is a warning, not a stop.
        assert!(step.contains("ldd") && step.contains("|| true"), "{step}");
        // Only report, never abort.
        assert!(!step.contains("exit 1"), "{step}");
    }

    #[test]
    fn run_step_aborts_on_error_in_and_chain() {
        let step = run_step("cd /work/src && cmake . && cmake --build .");
        assert!(step.starts_with("if ! ( cd /work/src && cmake . && cmake --build . ); then"));
        assert!(step.contains("echo '[build] step failed - aborting' >&2; exit 1; fi"));
    }

    #[test]
    fn packaging_script_install_map_wins_over_the_binary_name() {
        let dir = std::env::temp_dir().join(format!("git2pkg-binmap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("packaging/linux")).unwrap();
        std::fs::write(
            dir.join("packaging/linux/nfpm.yaml"),
            "contents:\n  - src: ${STAGE}/usr/bin/example-app\n  - src: ${STAGE}/usr/bin/example-app-cli\n",
        )
        .unwrap();
        // The installed CLI is a launcher, not the full engine binary.
        std::fs::write(
            dir.join("packaging/linux/package.sh"),
            "install -Dm755 \"$BIN/example-app-cli-bundle\" \"$STAGE/usr/bin/example-app-cli\"\n",
        )
        .unwrap();
        let output = std::process::Command::new("python3")
            .arg("-c")
            .arg(MANIFEST_BIN_MAP_PY)
            .current_dir(&dir)
            .output()
            .expect("python3");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "example-app\texample-app\nexample-app-cli\texample-app-cli-bundle\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn packaging_manifest_map_is_used_by_build_and_staging() {
        let build = cargo_build_step();
        let install = cargo_install_step("repo");
        for step in [build.as_str(), install.as_str()] {
            assert!(step.contains("manifest_bin_map()"), "{step}");
            assert!(step.contains("packaging/*/package.sh"), "{step}");
        }
        assert!(build.contains("--bin $name"));
        assert!(install.contains("$pkgdir/usr/bin/$dest_name"), "{install}");
    }

    #[cfg(unix)]
    #[test]
    fn a_mapped_binary_that_was_not_built_falls_back_to_the_manifest_name() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("git2pkg-binfall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("packaging/linux")).unwrap();
        std::fs::create_dir_all(dir.join("target/release")).unwrap();
        std::fs::write(
            dir.join("packaging/linux/nfpm.yaml"),
            "contents:\n  - src: ${STAGE}/usr/bin/example-app\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("packaging/linux/package.sh"),
            "install \"$BIN/example-app-other\" \"$STAGE/usr/bin/example-app\"\n",
        )
        .unwrap();
        let tool = dir.join("target/release/example-app");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!("pkgdir=out\n{}", cargo_install_step("example-app")))
            .env_remove("CARGO_TARGET_DIR")
            .current_dir(&dir)
            .output()
            .expect("bash");
        assert!(output.status.success(), "{output:?}");
        assert!(dir.join("out/usr/bin/example-app").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cargo_staging_searches_both_directories() {
        let build = cargo_build_step();
        let install = cargo_install_step("repo");
        assert!(build.contains("packaging/linux/nfpm.yaml"));
        assert!(build.contains("--bin"));
        assert!(build.contains("[build] Cargo bins from packaging manifest"));
        for script in [build.as_str(), install.as_str()] {
            assert!(script.contains("${CARGO_TARGET_DIR:-target}/release"));
            assert!(script.contains("install -Dm755") || build.contains(script));
        }
        assert!(install.contains("/work/dist"));
        assert!(install.contains("${CARGO_TARGET_DIR:-target}/release"));
        assert!(install.contains("[ -d \"$directory\" ] || continue"));
        assert!(install.contains("mkdir -p \"$pkgdir/usr/bin\""));
        assert!(install.contains("install -Dm755"));
        assert!(install.contains("build-script-*"));
        assert!(install.contains("exit 1"));
        assert!(install.contains("project='repo'"));
        assert!(install.contains("packaging/linux/nfpm.yaml"));
        assert!(install.contains("packaging manifest binaries"));
        assert!(install.contains("cargo metadata --no-deps"));
        assert!(install.contains("python3 -c"));
        assert!(install.contains(r#""$project"|"$project"-*"#));
        assert!(install.contains("selected=0"));
        assert!(install.contains("if [ \"$selected\" -eq 0 ]"));
        assert!(install.contains("[ \"$matched\" -eq 1 ]"));
        let strip = strip_payload_step();
        assert!(strip.contains("--strip-unneeded"));
        assert!(strip.contains("usr/bin usr/sbin usr/lib usr/lib64 usr/libexec"));
    }

    /// The step must survive files that are not ELF (scripts, placeholder
    /// libraries) and must never touch a symlink.
    #[cfg(unix)]
    #[test]
    fn strip_payload_step_handles_scripts_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("git2pkg-strip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("usr/bin")).unwrap();
        std::fs::create_dir_all(dir.join("usr/lib")).unwrap();
        let tool = dir.join("usr/bin/example-tool");
        std::fs::write(&tool, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("usr/lib/libexample.so.1.0"), "not an elf").unwrap();
        std::os::unix::fs::symlink("libexample.so.1.0", dir.join("usr/lib/libexample.so")).unwrap();

        let program = format!("pkgdir='{}'\n{}", dir.display(), strip_payload_step());
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(&program)
            .output()
            .expect("bash");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(tool.exists());
        assert!(dir.join("usr/lib/libexample.so.1.0").exists());
        assert!(dir
            .join("usr/lib/libexample.so")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cargo_build_error_aborts() {
        let build = cargo_build_step();
        assert!(build.contains("build_failed=0"));
        assert!(build.contains("cargo build --release || build_failed=1"));
        assert!(build.contains("if [ \"$build_failed\" -ne 0 ]"));
        assert!(build.contains("cargo build failed - see the compiler errors above"));
        assert!(build.contains("./x.py build --stage"));
        assert!(build.contains("|| exit 1"));
    }

    #[test]
    fn bootstrap_projects_build_via_x_py() {
        let build = cargo_build_step();
        assert!(build.contains("[ -f x.py ] && [ -d src/bootstrap ]"));
        assert!(build.contains("./x.py build --stage"));
        assert!(build.contains("llvm.download-ci-llvm=true"));
        let guard = bootstrap_install_guard();
        assert!(guard.contains("[ -f x.py ] && [ -d src/bootstrap ]"));
        assert!(guard.contains(
            "./x.py install --stage \"${GIT2PKG_BOOTSTRAP_STAGE:-1}\" --set install.prefix=/usr || exit 1"
        ));
        assert!(guard.contains("DESTDIR=\"$pkgdir\""));
        assert!(guard.contains("install.prefix=/usr"));
    }

    #[test]
    fn python_dependencies_land_in_the_package_script() {
        let runtime = vec!["python-example".to_string()];
        let optional = vec!["python-example-extra".to_string()];
        for family in [
            DistroFamily::Arch,
            DistroFamily::Debian,
            DistroFamily::Fedora,
            DistroFamily::Suse,
        ] {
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
                runtime_deps: &runtime,
                optional_deps: &optional,
                target: "test-target",
                description: "Example",
                license: "MIT",
                url: "https://example.invalid",
            };
            let script = generate(&ctx).join("\n");
            match family {
                DistroFamily::Arch => {
                    assert!(script.contains("depends=(\"python-example\")"), "{script}")
                }
                DistroFamily::Debian => {
                    assert!(script.contains("g2p_deps=(\"python-example\")"), "{script}");
                    assert!(
                        script.contains("for entry in \"${g2p_deps[@]}\""),
                        "{script}"
                    );
                }
                DistroFamily::Fedora | DistroFamily::Suse => {
                    assert!(script.contains("g2p_deps=(\"python-example\")"), "{script}");
                    assert!(script.contains("Requires: $dep"), "{script}");
                }
                DistroFamily::Unknown => {}
            }
            assert!(script.contains("python-example-extra"), "{script}");
            // Every format checks the repositories before it writes metadata.
            if family != DistroFamily::Unknown {
                assert!(script.contains("g2p_repo_has"), "{script}");
                assert!(
                    script.contains("[python] skipped unavailable distro dependencies"),
                    "{script}"
                );
            }
            let path = std::env::temp_dir().join(format!(
                "git2pkg-pydeps-{:?}-{}.sh",
                family,
                std::process::id()
            ));
            std::fs::write(&path, format!("{script}\n")).unwrap();
            let ok = std::process::Command::new("bash")
                .arg("-n")
                .arg(&path)
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            let _ = std::fs::remove_file(&path);
            assert!(ok, "invalid package script for {:?}", family);
        }
    }

    #[test]
    fn all_target_formats_produce_syntactically_valid_package_scripts() {
        let install = "mkdir -p \"$pkgdir/usr/bin\"";
        let asset = "true";
        for family in [
            DistroFamily::Arch,
            DistroFamily::Debian,
            DistroFamily::Fedora,
            DistroFamily::Suse,
        ] {
            let ctx = PackageContext {
                name: "repo",
                version: "1.0.0",
                family: &family,
                strategy: BuildStrategy::Default,
                has_pkgbuild: false,
                arch: PackageArch::Amd64,
                build_step: "true",
                install_step: install,
                asset_step: asset,
                runtime_deps: &[],
                optional_deps: &[],
                target: "test-target",
                description: "Test package",
                license: "MIT",
                url: "https://example.invalid",
            };
            let script = generate(&ctx).join("\n");
            assert!(!script.trim().is_empty());
            match family {
                DistroFamily::Arch => assert!(script.contains("bsdtar --zstd")),
                DistroFamily::Debian => assert!(script.contains("dpkg-deb --build")),
                DistroFamily::Fedora | DistroFamily::Suse => {
                    assert!(script.contains("rpmbuild"))
                }
                DistroFamily::Unknown => unreachable!(),
            }
            let path = std::env::temp_dir().join(format!(
                "git2pkg-format-{:?}-{}.sh",
                family,
                std::process::id()
            ));
            assert!(
                script.contains("step failed - aborting"),
                "build step is not fail-fast for {:?}",
                family
            );
            std::fs::write(&path, format!("{}\n", script)).unwrap();
            let ok = std::process::Command::new("bash")
                .arg("-n")
                .arg(&path)
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            let _ = std::fs::remove_file(&path);
            assert!(ok, "invalid package script for {:?}", family);
        }
    }

    #[test]
    fn native_recipes_may_install_below_opt() {
        let family = DistroFamily::Debian;
        let mut ctx = PackageContext {
            name: "example-app",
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
            description: "Example",
            license: "MIT",
            url: "https://example.invalid",
        };
        assert!(generate(&ctx).join("\n").contains(r"| \./opt/"));
        ctx.family = &DistroFamily::Fedora;
        assert!(generate(&ctx).join("\n").contains("^/(opt|usr/"));
    }

    #[test]
    fn only_64_bit_architectures_are_allowed() {
        assert!(PackageArch::Amd64.is_supported());
        assert!(PackageArch::Arm64.is_supported());
        for unsupported in ["i386", "i686", "x86", "armv7l"] {
            let arch = PackageArch::Other(unsupported.to_string());
            assert!(!arch.is_supported(), "{unsupported}");
            assert_eq!(arch.unsupported_label(), unsupported);
        }
    }

    #[test]
    fn architecture_is_mapped() {
        assert_eq!(PackageArch::Amd64.deb(), "amd64");
        assert_eq!(PackageArch::Amd64.rpm(), "x86_64");
        assert_eq!(PackageArch::Arm64.deb(), "arm64");
        assert_eq!(PackageArch::Arm64.rpm(), "aarch64");
        assert!(!PackageArch::detect().deb().is_empty());
    }

    /// `dpkg -S` only knows installed files. A library loaded only via `dlopen`
    /// is often not installed in the container at all - without `apt-file`
    /// the recommendation therefore stayed missing on Debian (measured: `dbus`
    /// was missing while the same project suggested `dbus` on Arch).
    #[test]
    fn dlopen_stage_fetches_apt_file_only_on_demand() {
        let step = dlopen_optional_step();
        assert!(step.contains("apt-get install -y -qq apt-file"), "{step}");
        assert!(step.contains("apt-file update"), "{step}");
        // Once per run, not per soname.
        assert!(step.contains("[ -z \"$aptfile_tried\" ]"), "{step}");
        // Without network the fetch must not abort the build.
        assert!(step.contains("|| true"), "{step}");
        // The query keeps the existing pattern: multiple matches are
        // resolved via the shortest path.
        assert!(step.contains("apt-file search"), "{step}");
    }

    #[test]
    fn dlopen_candidates_are_not_truncated() {
        assert!(!dlopen_optional_step().contains("NR <= 40"));
    }

    /// An unversioned name (`libfoo.so`) belongs to the development package or
    /// is shipped by foreign packages: in the Fedora repo a string
    /// `libjulia.so` produced the recommendation `julia` for a CAD program.
    /// Only versioned sonames count, and what the binary links itself is never
    /// optional - otherwise `Recommends: glibc` appears.
    #[test]
    fn dlopen_stage_requires_versioned_sonames_and_ignores_needed() {
        let step = dlopen_optional_step();
        assert!(step.contains(r"\.so\.[0-9]+"), "{step}");
        assert!(step.contains("grep -vxF -f \"$needed\""), "{step}");
        assert!(step.contains("readelf -d \"$file\""), "{step}");
    }

    /// `dpkg -S` and `apt-file` also name `libc6-i386` for `libc.so.6` -
    /// the 32-bit compatibility package, in `dpkg -S` even first. Both
    /// branches must discard such matches, otherwise a 64-bit package carries
    /// `Recommends: libc6-i386`.
    #[test]
    fn dlopen_stage_ignores_32_bit_matches() {
        let step = dlopen_optional_step();
        assert!(step.contains("g2p_is_32bit()"), "{step}");
        assert!(step.contains("*/lib32/*"), "{step}");
        assert!(step.contains("i386-linux-gnu"), "{step}");
        assert!(step.contains("*-i386"), "{step}");
        // One match in the dpkg branch and one in the apt-file branch.
        assert_eq!(
            step.matches("if g2p_is_32bit \"$line\"; then continue; fi")
                .count(),
            2,
            "{step}"
        );
    }

    #[test]
    fn a_resolved_python_package_replaces_the_conventional_name() {
        // openSUSE versions its Python packages: python3-yaml becomes
        // python313-PyYAML when that is what the repository offers.
        let script = format!(
            "g2p_repo_has() {{ [ \"$1\" = python313-PyYAML ]; }}\ng2p_repo_resolve() {{ if [ \"$1\" = python3-yaml ]; then printf 'python313-PyYAML\\n'; return 0; fi; if g2p_repo_has \"$1\"; then printf '%s\\n' \"$1\"; fi; }}\ng2p_deps=(python3-yaml hicolor-icon-theme)\n{}\nprintf '%s\\n' \"${{g2p_deps[@]}}\"",
            python_dependency_filter_step()
        );
        let output = std::process::Command::new("bash")
            .arg("-eo")
            .arg("pipefail")
            .arg("-c")
            .arg(&script)
            .output()
            .expect("bash");
        assert!(output.status.success(), "{output:?}");
        let kept = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            kept.lines().collect::<Vec<_>>(),
            ["python313-PyYAML", "hicolor-icon-theme"]
        );
    }

    #[test]
    fn unavailable_python_dependencies_are_dropped_and_logged() {
        // The filter uses the repository check of the target family; here it
        // is replaced by a stub that only knows one package.
        let script = format!(
            "g2p_repo_has() {{ [ \"$1\" = python3-present ]; }}\ng2p_repo_resolve() {{ if g2p_repo_has \"$1\"; then printf '%s\\n' \"$1\"; fi; }}\ng2p_deps=(python3-present hicolor-icon-theme python3-missing)\n{}\nprintf '%s\\n' \"${{g2p_deps[@]}}\"",
            python_dependency_filter_step()
        );
        let output = std::process::Command::new("bash")
            .arg("-eo")
            .arg("pipefail")
            .arg("-c")
            .arg(&script)
            .output()
            .expect("bash");
        assert!(output.status.success(), "{output:?}");
        let kept = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            kept.lines().collect::<Vec<_>>(),
            ["python3-present", "hicolor-icon-theme"]
        );
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(
            log.contains("[python] skipped unavailable distro dependencies: python3-missing"),
            "{log}"
        );
    }

    #[test]
    fn debian_repo_check_refreshes_missing_package_lists() {
        let script = python_repo_check_function(&DistroFamily::Debian);
        assert!(script.contains("ls -A /var/lib/apt/lists"), "{script}");
        assert!(script.contains("apt-get update"), "{script}");
        assert!(script.contains("apt-cache show"), "{script}");
    }

    #[test]
    fn every_family_checks_its_own_repository_tool() {
        assert!(python_repo_check_function(&DistroFamily::Arch).contains("pacman -Si"));
        assert!(python_repo_check_function(&DistroFamily::Arch).contains("g2p_repo_resolve"));
        let suse = python_repo_check_function(&DistroFamily::Suse);
        assert!(suse.contains("python3dist("), "{suse}");
        assert!(suse.contains("g2p_repo_resolve"), "{suse}");
        assert!(python_repo_check_function(&DistroFamily::Debian).contains("apt-cache show"));
        let fedora = python_repo_check_function(&DistroFamily::Fedora);
        assert!(fedora.contains("repoquery"), "{fedora}");
        let suse = python_repo_check_function(&DistroFamily::Suse);
        assert!(suse.contains("zypper"), "{suse}");
        assert!(suse.contains("<solvable"), "{suse}");
    }
}
