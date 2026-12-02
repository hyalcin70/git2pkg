//! Paket-Erzeugung pro Distribution, getrennt von der Container-Orchestrierung.
//!
//! `container.rs` baut und staged nach `$pkgdir`; dieses Modul schnürt daraus
//! `.pkg.tar.zst`, `.deb` bzw. `.rpm` und prüft anschließend den Inhalt.

pub mod arch;
pub mod debian;
pub mod rpm;
pub mod verify;

use crate::core::container::BuildStrategy;
use crate::core::distro::DistroFamily;

/// Host-/Container-Architektur, dynamisch statt hartcodiert.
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

    /// Nur 64-Bit-Ziele werden unterstuetzt.
    pub fn is_supported(&self) -> bool {
        matches!(self, Self::Amd64 | Self::Arm64)
    }

    /// Beschreibung der nicht unterstuetzten Architektur (fuer die Meldung).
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

/// Alles, was die Paket-Skripte brauchen - ohne Projekt-Sonderfälle.
pub struct PackageContext<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub description: &'a str,
    pub license: &'a str,
    pub url: &'a str,
    pub family: &'a DistroFamily,
    pub strategy: BuildStrategy,
    pub has_pkgbuild: bool,
    pub arch: PackageArch,
    pub build_step: &'a str,
    pub install_step: &'a str,
    pub asset_step: &'a str,
    /// Harte Laufzeitabhaengigkeiten aus dem Python-Projekt.
    pub runtime_deps: &'a [String],
    /// Optionale/schwere Laufzeitabhaengigkeiten (weak dependencies).
    pub optional_deps: &'a [String],
}

/// Debug-Symbole aus installierten Binaries entfernen, wenn `strip` vorhanden ist.
pub fn strip_binaries_step() -> &'static str {
    "strip --strip-unneeded \"$pkgdir\"/usr/bin/* 2>/dev/null || true"
}

/// Sucht nach Bibliotheken, die nur per `dlopen` geladen werden. Das ist eine
/// Heuristik: `readelf` sieht sie nicht. Deshalb werden Treffer ausschliesslich
/// als **optionale** Abhaengigkeit vorgeschlagen, nie als `Depends`.
///
/// Die Liste landet in `/work/g2p_optional_deps` (ausserhalb des Staging-Baums)
/// und wird von den Backends gelesen.
pub fn dlopen_optional_step() -> &'static str {
    r#"# Nur vollstaendige Sonames aus ELF-Dateien. Ein Treffer in einer
# Dokumentation oder einem Skript darf keine Abhaengigkeit erzeugen.
: > /work/g2p_optional_deps
# Eigene Bibliotheken sind keine externen Abhaengigkeiten. Ohne diesen Filter
# empfiehlt z. B. ein Paket mit libzstd.so.1 zusaetzlich das Systempaket.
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
      # Sonames, die das Binary selbst linkt, erscheinen auch in `strings`.
      # Ohne diese Liste wird aus `libc.so.6` eine Empfehlung fuer glibc.
      if command -v readelf >/dev/null 2>&1; then
        readelf -d "$file" 2>/dev/null | awk '/\(NEEDED\)/ { gsub(/[\[\]]/, "", $NF); print $NF }' >> "$needed" || true
      fi
    done
  done > "$raw"
  # Nur echte Laufzeit-Sonames: eine Soname traegt ihre Version (`libfoo.so.1`).
  # Der unversionierte Name (`libfoo.so`) gehoert zum Entwicklerpaket oder wird
  # von fremden Paketen mitgeliefert - so wurde aus einem einzelnen String
  # `Recommends: julia` fuer ein CAD-Programm. Zusaetzlich entfaellt alles, was
  # das Paket ohnehin schon hart linkt.
  candidates=$(grep -E '^lib[A-Za-z0-9._+-]+\.so\.[0-9]+(\.[0-9]+)*$' "$raw" 2>/dev/null | sort -u | grep -vxF -f "$needed" | awk 'NR <= 40' || true)
  manager=""
  if command -v pacman >/dev/null 2>&1; then manager=pacman
  elif command -v apt-get >/dev/null 2>&1; then manager=apt
  elif command -v dnf >/dev/null 2>&1; then manager=dnf
  elif command -v zypper >/dev/null 2>&1; then manager=zypper
  fi
  # 32-Bit-Kompatibilitaetspakete (libc6-i386) liefern dieselben Sonames unter
  # /lib32 und stehen in `dpkg -S` wie in `apt-file` vor der 64-Bit-Variante.
  # Fuer die unterstuetzten 64-Bit-Ziele sind sie falsch.
  g2p_is_32bit() {
    case "$1" in
      */lib32/*|*/i386-linux-gnu/*|*/i686-linux-gnu/*) return 0 ;;
    esac
    case "${1%%:*}" in
      *-i386|*-i686|lib32-*) return 0 ;;
    esac
    return 1
  }
  # zypper bietet keine verlaessliche Datei-zu-Paket-Abfrage; dort bleibt es
  # bei den harten Abhaengigkeiten.
  if [ -n "$manager" ] && [ "$manager" != zypper ]; then
    if [ "$manager" = pacman ]; then
      pacman -Fq libc.so.6 >/dev/null 2>&1 || pacman -Fy --noconfirm >/dev/null 2>&1 || true
    fi
    # `apt-file` wird erst beschafft, wenn `dpkg -S` eine Soname nicht kennt:
    # das betrifft genau die Bibliotheken, die nur zur Laufzeit geladen werden
    # und deshalb im Container gar nicht installiert sind.
    aptfile_tried=""
    for soname in $candidates; do
      # Datei oder Symlink mit dieser Soname liegt bereits im Paket.
      if [ -n "$provided_libs" ] && printf '%s\n' "$provided_libs" | awk -v s="$soname" '$0 == s || index($0, s ".") == 1 { found = 1 } END { exit(found ? 0 : 1) }'; then
        continue
      fi
      pkg=""
      case "$manager" in
        pacman)
          owners=$(pacman -Fq "$soname" 2>/dev/null || true)
          # `multilib` liefert dieselbe Soname als 32-Bit-Paket und steht in
          # der Ausgabe oft zuerst. Fuer die unterstuetzten 64-Bit-Ziele ist
          # das falsch.
          pkg=$(printf '%s\n' "$owners" | awk '!/^multilib\// && !/\/lib32-/ && NF && !found { print; found = 1 }')
          pkg=${pkg##*/}
          case "$pkg" in lib32-*) pkg="" ;; esac
          ;;
        apt)
          # `dpkg -S` kennt nur installierte Dateien und nennt das
          # 32-Bit-Paket vor der 64-Bit-Variante.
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
            # Mehrere Pakete koennen denselben Dateinamen enthalten (z. B. eine
            # Kompatibilitaetsschicht unter einem Unterordner). Der kuerzeste
            # Pfad ist die kanonische Bibliothek der Distribution.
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
        # Ein dlopen-Kandidat ist eine Laufzeitbibliothek; Entwicklerpakete
        # gehoeren nicht in eine optionale Laufzeitabhaengigkeit.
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

/// Weist auf Bibliothekspfade aus dem Build-Verzeichnis hin.
///
/// Superbuilds haengen ihren Binaries oft einen RUNPATH in den Build-Baum an
/// (`/work/deps-install/lib`). Das Paket entsteht dann fehlerfrei, startet auf
/// einem fremden Rechner aber nicht, weil der Pfad dort nicht existiert. Der
/// Hinweis hilft, die Ursache zu erkennen, ohne den Build abzubrechen.
pub fn build_path_warning_step() -> &'static str {
    r#"if command -v readelf >/dev/null 2>&1; then
  # Zeilenweise lesen: `for f in $(find ...)` zerlegt Pfade mit Leerzeichen.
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

/// Kennzeichen, die eine Version unter die Endversion stellen muessen.
/// Kennzeichen einer Vorabversion. Diese Liste gilt fuer alle Paketformate und
/// fuer die Versionsauswahl beim Klonen - zwei getrennte Listen waren die
/// Ursache dafuer, dass `dev` und `nightly` nur an einer Stelle bekannt waren.
pub const PRERELEASE_MARKERS: [&str; 6] = ["alpha", "beta", "rc", "pre", "dev", "nightly"];

/// Zerlegt eine Version an ihrem ersten Vorab-Kennzeichen:
/// `0.2.0.alpha.39` wird zu `("0.2.0", "alpha.39")`.
///
/// Ohne diese Trennung gilt `0.2.0.alpha.39` bei `dpkg`, `rpm` und `pacman`
/// als **neuer** als `0.2.0`, und ein spaeteres Release waere ein Downgrade.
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
            // `1.2.0.beta1` und `1.2.0beta1` sind beide Vorabversionen.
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

/// Paketversion fuer Debian und RPM: die Tilde sortiert Vorabversionen
/// unterhalb der Endversion (`0.2.0~alpha.39 < 0.2.0`).
pub fn tilde_version(version: &str) -> String {
    match split_prerelease(version) {
        Some((core, rest)) => format!("{core}~{rest}"),
        None => version.to_string(),
    }
}

/// Paketversion fuer Arch: das Kennzeichen haengt direkt an der Endversion
/// (`0.2.0alpha.39`), weil `pacman` dort `alpha`/`beta`/`rc`/`pre` als
/// vorab einordnet. Mit Punkt dazwischen gilt das Paket als neuer.
pub fn arch_version(version: &str) -> String {
    let text = match split_prerelease(version) {
        Some((core, rest)) => format!("{core}{rest}"),
        None => version.to_string(),
    };
    text.replace('-', "_")
}

/// Führt einen zusammengesetzten Shell-Schritt fail-fast aus. `set -e` allein
/// beendet ein Skript bei einem Fehler innerhalb einer `&&`-Kette nicht;
/// deshalb wird der Status der gesamten Kette explizit geprüft.
pub fn run_step(command: &str) -> String {
    format!("if ! ( {command} ); then echo '[build] step failed - aborting' >&2; exit 1; fi")
}

/// Cargo-Build: baut bevorzugt nur die Binaries aus dem Projekt-Packaging-
/// Manifest (`nfpm`). Ohne Manifest bleibt der bisherige Workspace-Build.
pub fn cargo_build_step() -> String {
    r#"mkdir -p /work/dist "${CARGO_TARGET_DIR:-target}/release"
# Upstream-Bootstrap-Projekte (Rust-Compiler & Verwandte) bringen ein eigenes
# Build-System im Wurzelverzeichnis mit (`x.py` + `src/bootstrap`). Sie sind
# kein normales Cargo-Projekt: ein `cargo build` scheitert dort an Nightly-
# Features und fehlender Bootstrap-Konfiguration.
if [ -f x.py ] && [ -d src/bootstrap ]; then
  echo '[build] upstream bootstrap detected (x.py) - using the project build system' >&2
  if [ ! -f bootstrap.toml ] && [ ! -f config.toml ]; then
    ./configure --prefix=/usr --set llvm.download-ci-llvm=true
  fi
  ./x.py build --stage "${GIT2PKG_BOOTSTRAP_STAGE:-1}" || exit 1
  exit 0
fi
bins=""
for manifest in packaging/linux/nfpm.yaml nfpm.yaml packaging/nfpm.yaml; do
  [ -f "$manifest" ] || continue
  bins=$(python3 -c '
import re, sys
text = open(sys.argv[1], encoding="utf-8").read()
seen = []
for line in text.splitlines():
    match = re.search(r"src:\s*.*?/usr/bin/([A-Za-z0-9._+-]+)", line)
    if match and match.group(1) not in seen:
        seen.append(match.group(1))
        print(match.group(1))
' "$manifest" 2>/dev/null)
  [ -n "$bins" ] && break
done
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
# `set -e` ist innerhalb der Fehlerpruefung des Aufrufers abgeschaltet; ein
# fehlgeschlagenes `cargo build` muss deshalb explizit zum Abbruch fuehren,
# sonst laeuft der Installationsschritt ohne Binaries weiter.
if [ "$build_failed" -ne 0 ]; then
  echo '[build] cargo build failed - see the compiler errors above' >&2
  exit 1
fi
for directory in "${CARGO_TARGET_DIR:-target}/release" target/release /work/dist; do
  [ -d "$directory" ] || continue
  find "$directory" -maxdepth 1 -type f -executable ! -name '*.so' ! -name '*.d' ! -name '*.rlib' ! -name 'build-script-*' -exec cp {} /work/dist/ \; 2>/dev/null
done"#
        .to_string()
}

/// Cargo-Staging: wählt zuerst die Binaries des Pakets, dessen Name zum
/// Projekt passt (über `cargo metadata`). Danach greift der Projekt-Präfix,
/// zuletzt der bisherige Fallback auf alle gebauten Binaries.
pub fn cargo_install_step(project_name: &str) -> String {
    let project = project_name.replace('\'', "'\\''");
    format!(
        r#"mkdir -p "$pkgdir/usr/bin"
project='{project}'
selected=0
manifest_bins=""
for manifest in packaging/linux/nfpm.yaml nfpm.yaml packaging/nfpm.yaml; do
  [ -f "$manifest" ] || continue
  manifest_bins=$(python3 -c '
import re, sys
text = open(sys.argv[1], encoding="utf-8").read()
seen = []
for line in text.splitlines():
    match = re.search(r"src:\s*.*?/usr/bin/([A-Za-z0-9._+-]+)", line)
    if match and match.group(1) not in seen:
        seen.append(match.group(1))
        print(match.group(1))
' "$manifest" 2>/dev/null)
  [ -n "$manifest_bins" ] && break
done
if [ -n "$manifest_bins" ]; then
  echo "[pkg] packaging manifest binaries: $(echo $manifest_bins)"
  for name in $manifest_bins; do
    for directory in "${{CARGO_TARGET_DIR:-target}}/release" target/release /work/dist; do
      if [ -x "$directory/$name" ]; then
        install -Dm755 "$directory/$name" "$pkgdir/usr/bin/"
        selected=1
        break
      fi
    done
  done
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
fi"#
    )
}

/// Upstream-Bootstrap-Installation (`x.py install`): nur fuer Projekte mit
/// eigenem Build-System im Wurzelverzeichnis (`x.py` + `src/bootstrap`).
/// Wird dem Cargo-Installationsschritt vorangestellt.
pub fn bootstrap_install_guard() -> &'static str {
    r#"if [ -f x.py ] && [ -d src/bootstrap ]; then
  echo '[pkg] upstream bootstrap detected - installing via x.py' >&2
  DESTDIR="$pkgdir" ./x.py install --stage "${GIT2PKG_BOOTSTRAP_STAGE:-1}" --set install.prefix=/usr
  exit 0
fi
"#
}

/// Erzeugt die Shell-Zeilen zum Schnüren des passenden Systempakets.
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
    fn vorabversionen_sortieren_in_allen_formaten_unter_der_endversion() {
        // Debian und RPM: `~` vor dem Kennzeichen.
        assert_eq!(tilde_version("0.2.0.alpha.39"), "0.2.0~alpha.39");
        assert_eq!(tilde_version("1.2.3.beta.4"), "1.2.3~beta.4");
        assert_eq!(tilde_version("2.1.0.rc1"), "2.1.0~rc1");
        assert_eq!(tilde_version("1.0.0"), "1.0.0");
        // Arch: Kennzeichen direkt anhaengen, sonst gilt es als neuer.
        assert_eq!(arch_version("0.2.0.alpha.39"), "0.2.0alpha.39");
        assert_eq!(arch_version("2.1.0.rc1"), "2.1.0rc1");
        assert_eq!(arch_version("1.0.0"), "1.0.0");
        // dev und nightly sind ebenfalls Vorabversionen.
        assert_eq!(tilde_version("1.2.0.dev"), "1.2.0~dev");
        assert_eq!(tilde_version("1.2.0.nightly"), "1.2.0~nightly");
        assert_eq!(arch_version("1.2.0.dev"), "1.2.0dev");
        assert_eq!(arch_version("1.2.0.nightly"), "1.2.0nightly");
        // Ein Name, der nur zufaellig mit einem Kennzeichen beginnt, bleibt.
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
    fn snapshot_versionen_sortieren_in_allen_formaten() {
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
        // Auch ohne die externen Werkzeuge muss die Umformung stimmen.
        assert_eq!(arch_version("1.0.0.r5.gabc1234"), "1.0.0.r5.gabc1234");
        assert_eq!(
            tilde_version("1.0.0.alpha.2.r5.gabc1234"),
            "1.0.0~alpha.2.r5.gabc1234"
        );
    }

    #[test]
    fn build_pfade_in_binaries_werden_gemeldet() {
        let step = build_path_warning_step();
        assert!(step.contains("readelf -d"), "{step}");
        assert!(step.contains("/work/"), "{step}");
        assert!(step.contains("[warn]"), "{step}");
        // `ldd` exits 1 when a library is missing; that is a warning, not a stop.
        assert!(step.contains("ldd") && step.contains("|| true"), "{step}");
        // Nur melden, nie abbrechen.
        assert!(!step.contains("exit 1"), "{step}");
    }

    #[test]
    fn run_step_bricht_bei_fehler_in_und_kette_ab() {
        let step = run_step("cd /work/src && cmake . && cmake --build .");
        assert!(step.starts_with("if ! ( cd /work/src && cmake . && cmake --build . ); then"));
        assert!(step.contains("echo '[build] step failed - aborting' >&2; exit 1; fi"));
    }

    #[test]
    fn cargo_staging_sucht_beide_verzeichnisse() {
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
        assert!(strip_binaries_step().contains("--strip-unneeded"));
    }

    #[test]
    fn cargo_build_fehler_bricht_ab() {
        let build = cargo_build_step();
        assert!(build.contains("build_failed=0"));
        assert!(build.contains("cargo build --release || build_failed=1"));
        assert!(build.contains("if [ \"$build_failed\" -ne 0 ]"));
        assert!(build.contains("cargo build failed - see the compiler errors above"));
        assert!(build.contains("./x.py build --stage"));
        assert!(build.contains("|| exit 1"));
    }

    #[test]
    fn bootstrap_projekte_bauen_ueber_x_py() {
        let build = cargo_build_step();
        assert!(build.contains("[ -f x.py ] && [ -d src/bootstrap ]"));
        assert!(build.contains("./x.py build --stage"));
        assert!(build.contains("llvm.download-ci-llvm=true"));
        let guard = bootstrap_install_guard();
        assert!(guard.contains("[ -f x.py ] && [ -d src/bootstrap ]"));
        assert!(guard.contains("./x.py install"));
        assert!(guard.contains("DESTDIR=\"$pkgdir\""));
        assert!(guard.contains("install.prefix=/usr"));
    }

    #[test]
    fn python_abhaengigkeiten_landen_im_paketskript() {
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
                    assert!(
                        script.contains("for entry in \"python-example\""),
                        "{script}"
                    )
                }
                DistroFamily::Fedora | DistroFamily::Suse => {
                    assert!(script.contains("Requires: python-example"), "{script}")
                }
                DistroFamily::Unknown => {}
            }
            assert!(script.contains("python-example-extra"), "{script}");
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
            assert!(ok, "ungueltiges Paketskript fuer {:?}", family);
        }
    }

    #[test]
    fn alle_zielformate_erzeugen_syntaktisch_gueltige_paketskripte() {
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
                "Build-Schritt ist nicht fail-fast fuer {:?}",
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
            assert!(ok, "ungueltiges Paketskript fuer {:?}", family);
        }
    }

    #[test]
    fn nur_64_bit_architekturen_sind_erlaubt() {
        assert!(PackageArch::Amd64.is_supported());
        assert!(PackageArch::Arm64.is_supported());
        for unsupported in ["i386", "i686", "x86", "armv7l"] {
            let arch = PackageArch::Other(unsupported.to_string());
            assert!(!arch.is_supported(), "{unsupported}");
            assert_eq!(arch.unsupported_label(), unsupported);
        }
    }

    #[test]
    fn architektur_wird_gemapped() {
        assert_eq!(PackageArch::Amd64.deb(), "amd64");
        assert_eq!(PackageArch::Amd64.rpm(), "x86_64");
        assert_eq!(PackageArch::Arm64.deb(), "arm64");
        assert_eq!(PackageArch::Arm64.rpm(), "aarch64");
        assert!(!PackageArch::detect().deb().is_empty());
    }

    /// `dpkg -S` kennt nur installierte Dateien. Eine nur per `dlopen` geladene
    /// Bibliothek ist im Container oft gar nicht installiert - ohne `apt-file`
    /// blieb die Empfehlung auf Debian deshalb aus (gemessen: `dbus` fehlte,
    /// waehrend dasselbe Projekt auf Arch `dbus` vorschlug).
    #[test]
    fn dlopen_stufe_beschafft_apt_file_erst_bei_bedarf() {
        let step = dlopen_optional_step();
        assert!(step.contains("apt-get install -y -qq apt-file"), "{step}");
        assert!(step.contains("apt-file update"), "{step}");
        // Einmal je Lauf, nicht je Soname.
        assert!(step.contains("[ -z \"$aptfile_tried\" ]"), "{step}");
        // Ohne Netz darf die Beschaffung den Build nicht abbrechen.
        assert!(step.contains("|| true"), "{step}");
        // Die Abfrage bleibt beim vorhandenen Muster: mehrere Treffer werden
        // ueber den kuerzesten Pfad aufgeloest.
        assert!(step.contains("apt-file search"), "{step}");
    }

    /// Ein unversionierter Name (`libfoo.so`) gehoert zum Entwicklerpaket oder
    /// wird von fremden Paketen mitgeliefert: im Fedora-Repo ergab ein String
    /// `libjulia.so` die Empfehlung `julia` fuer ein CAD-Programm. Nur
    /// versionierte Sonames zaehlen, und was das Binary selbst linkt, ist nie
    /// optional - sonst entsteht `Recommends: glibc`.
    #[test]
    fn dlopen_stufe_verlangt_versionierte_sonames_und_ignoriert_needed() {
        let step = dlopen_optional_step();
        assert!(step.contains(r"\.so\.[0-9]+"), "{step}");
        assert!(step.contains("grep -vxF -f \"$needed\""), "{step}");
        assert!(step.contains("readelf -d \"$file\""), "{step}");
    }

    /// `dpkg -S` und `apt-file` nennen fuer `libc.so.6` auch `libc6-i386` -
    /// das 32-Bit-Kompatibilitaetspaket, in `dpkg -S` sogar zuerst. Beide
    /// Zweige muessen solche Treffer verwerfen, sonst traegt ein 64-Bit-Paket
    /// `Recommends: libc6-i386`.
    #[test]
    fn dlopen_stufe_ignoriert_32_bit_treffer() {
        let step = dlopen_optional_step();
        assert!(step.contains("g2p_is_32bit()"), "{step}");
        assert!(step.contains("*/lib32/*"), "{step}");
        assert!(step.contains("i386-linux-gnu"), "{step}");
        assert!(step.contains("*-i386"), "{step}");
        // Ein Treffer im dpkg-Zweig und einer im apt-file-Zweig.
        assert_eq!(
            step.matches("if g2p_is_32bit \"$line\"; then continue; fi")
                .count(),
            2,
            "{step}"
        );
    }
}
