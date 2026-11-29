//! Gemeinsame Inhaltsprüfung für `.pkg.tar.zst`, `.deb` und `.rpm`.

use crate::core::container::{BuildConfig, BuildContainer};
use crate::core::resolver::MappingStore;
use std::path::Path;
use std::sync::mpsc::Sender;

pub fn archive_listing_command(kind: &str, path: &str) -> String {
    match kind {
        "pkg" => format!("tar -tvf '{0}' 2>/dev/null || tar --zstd -tvf '{0}'", path),
        "deb" => format!("dpkg-deb -c '{}'", path),
        "rpm" => format!("rpm -qlp '{}'", path),
        _ => String::new(),
    }
}

/// `rpm -qlp` liefert keine Größen - die kommen aus der Paketabfrage.
pub fn rpm_size_command(path: &str) -> String {
    format!("rpm -qp --qf '%{{SIZE}}\\n' '{}'", path)
}

/// Zählt echte Nutzdateien im Paket und ignoriert reine Metadaten.
#[allow(dead_code)]
pub fn listing_payload(text: &str, kind: &str) -> (usize, u64, bool) {
    listing_payload_with_size(text, kind, None)
}

pub fn listing_payload_with_size(
    text: &str,
    kind: &str,
    forced_bytes: Option<u64>,
) -> (usize, u64, bool) {
    let prefixes = [
        "usr/bin/",
        "usr/sbin/",
        "usr/lib/",
        "usr/lib64/",
        "usr/share/",
        "opt/",
        "bin/",
        "lib/",
    ];
    let metadata = [
        ".PKGINFO",
        ".BUILDINFO",
        ".MTREE",
        ".INSTALL",
        ".Changelog",
        ".FILELIST",
        "DEBIAN",
    ];
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut has_size = false;

    for line in text.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }
        if kind != "rpm" {
            let flags = tokens[0];
            if !(flags.starts_with('-') || flags.starts_with('l')) {
                continue;
            }
        }
        let raw_path = if kind == "rpm" {
            tokens[0]
        } else {
            *tokens.last().unwrap()
        };
        let path = raw_path.trim_start_matches("./").trim_start_matches('/');
        if path.ends_with('/')
            || metadata
                .iter()
                .any(|m| path.split('/').any(|seg| seg == *m))
        {
            continue;
        }
        if !prefixes.iter().any(|prefix| path.starts_with(prefix)) {
            continue;
        }
        let size = match kind {
            "deb" => tokens.get(2).and_then(|value| value.parse::<u64>().ok()),
            "pkg" => tokens.get(3).and_then(|value| value.parse::<u64>().ok()),
            _ => None,
        };
        if size.is_some() {
            has_size = true;
        }
        bytes += size.unwrap_or(0);
        files += 1;
    }

    if let Some(total) = forced_bytes {
        bytes = total;
        has_size = true;
    }
    (files, bytes, has_size)
}

/// Liefert alle Dateien unter den ausführbaren Standardpfaden.
fn listing_program_paths(text: &str, kind: &str) -> Vec<String> {
    let prefixes = ["usr/bin/", "usr/local/bin/", "bin/", "usr/sbin/", "opt/"];
    let mut paths = Vec::new();
    for line in text.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }
        if kind != "rpm" {
            let flags = tokens[0];
            if !(flags.starts_with('-') || flags.starts_with('l')) {
                continue;
            }
        }
        let raw = if kind == "rpm" {
            tokens[0]
        } else {
            *tokens.last().unwrap()
        };
        let path = raw.trim_start_matches("./").trim_start_matches('/');
        if prefixes.iter().any(|prefix| path.starts_with(prefix)) && !path.ends_with('/') {
            paths.push(path.to_string());
        }
    }
    paths
}

/// Zählt echte Programmdateien in den ausführbaren Standardpfaden.
pub fn listing_program_files(text: &str, kind: &str) -> usize {
    listing_program_paths(text, kind).len()
}

/// Liefert die Basisnamen der Programmdateien in Kleinschreibung.
fn listing_program_names(text: &str, kind: &str) -> Vec<String> {
    listing_program_paths(text, kind)
        .iter()
        .filter_map(|path| path.rsplit('/').next())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Shell-Befehl, der die `.desktop`-Dateien aus einem Paket ausliest.
///
/// Pakete ohne Desktop-Eintrag sind der Normalfall. `tar` und `cpio` enden
/// dann mit Exit-Code 2 ("nicht im Archiv enthalten"), was in den Build-Logs
/// wie ein Fehler aussah, obwohl die Pruefung erfolgreich war. Deshalb endet
/// jeder Befehl neutral.
pub fn desktop_entry_command(kind: &str, path: &str) -> String {
    match kind {
        "pkg" => format!(
            "tar --zstd -xOf '{0}' --wildcards 'usr/share/applications/*.desktop' 2>/dev/null || bsdtar -xOf '{0}' 'usr/share/applications/*.desktop' 2>/dev/null || true",
            path
        ),
        "deb" => format!(
            "dpkg-deb --fsys-tarfile '{0}' 2>/dev/null | tar -xO --wildcards '*usr/share/applications/*.desktop' 2>/dev/null || true",
            path
        ),
        "rpm" => format!(
            "rpm2cpio '{0}' 2>/dev/null | cpio -i --to-stdout --quiet '*usr/share/applications/*.desktop' 2>/dev/null || true",
            path
        ),
        _ => String::new(),
    }
}

/// Liest die Programmnamen aus den `Exec=`-Zeilen von Desktop-Dateien.
pub fn desktop_exec_names(text: &str) -> Vec<String> {
    // Huelle-Programme, die selbst nicht im Paket liegen muessen.
    const WRAPPERS: &[&str] = &["env", "sh", "bash", "dash", "zsh", "exec", "nohup"];
    let mut names = Vec::new();
    for line in text.lines() {
        let Some(value) = line.trim().strip_prefix("Exec=") else {
            continue;
        };
        // Eintraege wie `Exec=/bin/sh -c "$SHELL -i -c example-app"` nennen das
        // eigentliche Programm erst hinter der Shell. Deshalb wird der erste
        // plausible Programmtoken gesucht, nicht nur der erste Token.
        let mut found: Option<String> = None;
        for raw in value.split_whitespace() {
            let token = raw
                .trim_matches(|c| c == '"' || c == '\'')
                .trim_start_matches('\\');
            if token.is_empty()
                || token.starts_with('-')
                || token.starts_with('$')
                || token.contains('=')
            {
                continue;
            }
            let name = Path::new(token)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(token)
                .to_ascii_lowercase();
            if name.is_empty() || WRAPPERS.contains(&name.as_str()) {
                continue;
            }
            found = Some(name);
            break;
        }
        if let Some(name) = found {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// Ein Paket mit Desktop-Eintrag muss die dort genannte Binary enthalten.
fn desktop_binary_missing(listing: &str, kind: &str, desktop_text: &str) -> bool {
    let execs = desktop_exec_names(desktop_text);
    if execs.is_empty() {
        return false;
    }
    let programs = listing_program_names(listing, kind);
    !execs
        .iter()
        .any(|exec| programs.iter().any(|program| program == exec))
}

/// Ergebnis der Paketprüfung. Der Aufrufer entscheidet anhand dieses
/// Ergebnisses, ob die nächste Strategiestufe versucht wird.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyOutcome {
    Ok,
    /// Kompiliertes Projekt, aber das Paket enthält keine Programmdateien.
    NoProgramFiles,
    /// Desktop-Eintrag vorhanden, aber die dort genannte Binary fehlt.
    MissingDesktopBinary,
    /// Paket ist leer oder besteht nur aus Metadaten.
    Invalid,
}

/// Prüft alle gebauten Pakete im Container. Ein Paket ohne Nutzdateien wird
/// entfernt und führt zum automatischen Wechsel auf die nächste Strategie.
pub fn verify_built_packages(
    container: &BuildContainer,
    config: &BuildConfig,
    tx: &Sender<crate::core::container::BuildEvent>,
    compiled: bool,
    strategy_label: &str,
    mappings: &mut MappingStore,
) -> VerifyOutcome {
    let Ok(listing) = container.exec("find /work/dist -maxdepth 1 -type f", tx) else {
        return VerifyOutcome::Ok;
    };
    let mut checked = 0usize;
    let mut invalid: Vec<String> = Vec::new();
    let mut compiled_without_program = false;
    let mut desktop_without_binary = false;
    // Pakete dieses Laufs, die zwar Dateien enthalten, aber kein Programm.
    let mut without_program: Vec<String> = Vec::new();
    // Mindestens ein Paket des Laufs enthaelt ein Programm.
    let mut produced_program = false;

    for raw in listing.text.lines() {
        let path = raw.trim();
        if !path.starts_with("/work/dist/")
            || !path
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
        {
            continue;
        }
        let kind = if path.ends_with(".pkg.tar.zst") {
            "pkg"
        } else if path.ends_with(".deb") {
            "deb"
        } else if path.ends_with(".rpm") {
            "rpm"
        } else {
            continue;
        };
        checked += 1;
        let Ok(output) = container.exec(&archive_listing_command(kind, path), tx) else {
            invalid.push(path.to_string());
            continue;
        };
        let forced_bytes = if kind == "rpm" {
            container
                .exec(&rpm_size_command(path), tx)
                .ok()
                .and_then(|query| {
                    let total: u64 = query
                        .text
                        .lines()
                        .filter_map(|line| line.trim().parse::<u64>().ok())
                        .sum();
                    if total > 0 {
                        Some(total)
                    } else {
                        None
                    }
                })
        } else {
            None
        };
        let (files, bytes, has_size) = listing_payload_with_size(&output.text, kind, forced_bytes);
        let program_files = listing_program_files(&output.text, kind);
        let desktop_text = container
            .exec(&desktop_entry_command(kind, path), tx)
            .map(|output| output.text)
            .unwrap_or_default();
        let missing_desktop_binary =
            compiled && desktop_binary_missing(&output.text, kind, &desktop_text);
        // Ein enthaltenes Programm ist der staerkste Beleg fuer ein
        // gueltiges Paket - unabhaengig von seiner Groesse. Die Groessen-
        // heuristik greift nur, wenn keine Programmdatei erkannt wird.
        let plausible = !missing_desktop_binary
            && if program_files > 0 {
                true
            } else if compiled {
                false
            } else {
                files > 0 && (!has_size || bytes >= 256 || files >= 2)
            };
        if plausible {
            produced_program |= program_files > 0;
        } else if missing_desktop_binary {
            desktop_without_binary = true;
            invalid.push(path.to_string());
        } else if program_files == 0 && files > 0 {
            // Kann ein Teilpaket sein (Daten, Doku, Entwicklungsdateien). Erst
            // nach der Schleife entscheiden: nur wenn kein einziges Paket dieses
            // Laufs ein Programm enthaelt, ist es ein Fehler.
            without_program.push(path.to_string());
        } else {
            invalid.push(path.to_string());
        }
    }

    if produced_program {
        // Teilpakete ohne Programm sind bei geteilten Paketen normal.
        without_program.clear();
    } else if !without_program.is_empty() {
        compiled_without_program = true;
        invalid.append(&mut without_program);
    }

    if checked == 0 || invalid.is_empty() {
        return VerifyOutcome::Ok;
    }

    let outcome = if desktop_without_binary {
        mappings.mark_incomplete_strategy(&config.url, strategy_label);
        let _ = tx.send(crate::core::container::BuildEvent::Log(
            "[warn] produced package declares a desktop entry but does not contain its executable - marking strategy as incomplete"
                .to_string(),
        ));
        VerifyOutcome::MissingDesktopBinary
    } else if compiled_without_program {
        mappings.mark_incomplete_strategy(&config.url, strategy_label);
        let _ = tx.send(crate::core::container::BuildEvent::Log(
            "[warn] produced package contains no program files - marking strategy as incomplete"
                .to_string(),
        ));
        VerifyOutcome::NoProgramFiles
    } else {
        let _ = tx.send(crate::core::container::BuildEvent::Log(
            "[warn] produced package is empty or invalid - switching to the next strategy"
                .to_string(),
        ));
        VerifyOutcome::Invalid
    };
    for path in invalid {
        let _ = container.exec(&format!("rm -f '{}'", path), tx);
    }
    outcome
}

#[cfg(test)]
mod exec_tests {
    use super::desktop_exec_names;

    #[test]
    fn exec_hinter_shell_wird_erkannt() {
        let text = "Name=example-app\nExec=/bin/sh -c \"\\$SHELL -i -c example-app\"\n";
        assert_eq!(desktop_exec_names(text), vec!["example-app".to_string()]);

        let console = "Exec=/bin/sh -c \"\\$SHELL -i -c 'example-app --pause-on-exit=if-error'\"\n";
        assert_eq!(desktop_exec_names(console), vec!["example-app".to_string()]);
    }

    #[test]
    fn exec_mit_env_und_pfad_wird_erkannt() {
        assert_eq!(
            desktop_exec_names("Exec=env LC_ALL=C /usr/bin/sample-tool --run\n"),
            vec!["sample-tool".to_string()]
        );
        assert_eq!(
            desktop_exec_names("Exec=example-app %f\n"),
            vec!["example-app".to_string()]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programmdateien_werden_in_allen_formaten_erkannt() {
        // RPM listet absolute Pfade, .deb und Arch listen mit fuehrendem "./".
        assert_eq!(
            listing_program_files("/usr/bin/example-app\n/usr/share/doc/x\n", "rpm"),
            1
        );
        assert_eq!(
            listing_program_files(
                "-rwxr-xr-x root/root 1234 ./usr/bin/example-app\n-rw-r--r-- root/root 10 ./usr/share/doc/x\n",
                "deb"
            ),
            1
        );
        assert_eq!(
            listing_program_files("-rwxr-xr-x 0 0 10 usr/bin/tool\n", "pkg"),
            1
        );
        // Ein reines Datenpaket hat kein Programm.
        assert_eq!(
            listing_program_files("/usr/share/sample/data.txt\n", "rpm"),
            0
        );
    }

    #[test]
    fn rpm_size_abfrage_ist_enthalten() {
        assert!(rpm_size_command("/work/dist/app.rpm").contains("%{SIZE}"));
    }

    #[test]
    fn metadaten_und_verzeichnisse_zaehlen_nicht_als_inhalt() {
        let listing = "drwxr-xr-x 0 0 0 ./\n\
-rw-r--r-- 0 0 120 .PKGINFO\n\
-rw-r--r-- 0 0 40 .BUILDINFO\n\
-rw-r--r-- 0 0 60 .MTREE\n\
-rw-r--r-- 0 0 20 DEBIAN/control\n";
        let (files, _, _) = listing_payload_with_size(listing, "pkg", Some(6075));
        assert_eq!(files, 0);
        assert_eq!(listing_program_files(listing, "pkg"), 0);
    }

    #[test]
    fn echte_programmdatei_wird_als_solche_erkannt() {
        let listing = "drwxr-xr-x 0 0 0 usr/bin/\n\
-rwxr-xr-x 0 0 4096 usr/bin/app\n\
-rw-r--r-- 0 0 12 usr/share/app/data.txt\n";
        assert_eq!(listing_program_files(listing, "pkg"), 1);
        let rpm_listing = "/usr/bin/app\n/usr/share/app/data.txt\n";
        assert_eq!(listing_program_files(rpm_listing, "rpm"), 1);
    }

    #[test]
    fn deb_metadaten_alleine_sind_unvollstaendig() {
        let meta = "-rw-r--r-- root/root 100 2026-01-01 00:00 DEBIAN/control\n\
-rw-r--r-- root/root 40 2026-01-01 00:00 usr/share/doc/repo/copyright\n";
        assert_eq!(listing_program_files(meta, "deb"), 0);
        let with_binary = "-rwxr-xr-x root/root 4096 2026-01-01 00:00 usr/bin/repo\n";
        assert_eq!(listing_program_files(with_binary, "deb"), 1);
    }

    #[test]
    fn rpm_programmdatei_wird_erkannt() {
        let listing = "/usr/bin/repo\n/usr/share/repo/data.txt\n";
        assert_eq!(listing_program_files(listing, "rpm"), 1);
        assert_eq!(
            listing_program_files("/usr/share/repo/data.txt\n", "rpm"),
            0
        );
    }

    #[test]
    fn rpm_groesse_wird_uebernommen() {
        let listing = "/usr/bin/app\n/usr/share/app/data.txt\n";
        let (files, bytes, has_size) = listing_payload_with_size(listing, "rpm", Some(4096));
        assert_eq!(files, 2);
        assert_eq!(bytes, 4096);
        assert!(has_size);
    }

    #[test]
    fn desktop_exec_namen_werden_geparst() {
        assert_eq!(
            desktop_exec_names("Exec=sample-tool %U\nTryExec=sample-tool\n"),
            vec!["sample-tool"]
        );
        assert_eq!(
            desktop_exec_names("Exec=/usr/bin/app --flag\nExec=env FOO=bar other\n"),
            vec!["app", "other"]
        );
        assert!(desktop_exec_names("Name=App\nIcon=app\n").is_empty());
        // Hinter einer Shell steht das eigentliche Programm.
        assert_eq!(
            desktop_exec_names("Exec=sh -c 'app'\n"),
            vec!["app".to_string()]
        );
    }

    #[test]
    fn paket_mit_desktop_eintrag_ohne_binary_wird_erkannt() {
        let wrong = "-rwxr-xr-x 0 0 4096 usr/bin/uv\n\
-rw-r--r-- 0 0 120 usr/share/applications/sample-tool.desktop\n";
        assert!(desktop_binary_missing(wrong, "pkg", "Exec=sample-tool\n"));

        let correct = "-rwxr-xr-x 0 0 4096 usr/bin/sample-tool\n\
-rw-r--r-- 0 0 120 usr/share/applications/sample-tool.desktop\n";
        assert!(!desktop_binary_missing(
            correct,
            "pkg",
            "Exec=sample-tool\n"
        ));

        assert!(!desktop_binary_missing("usr/bin/uv\n", "pkg", ""));
    }

    #[test]
    fn desktop_befehl_kennt_alle_paketformate() {
        for kind in ["pkg", "deb", "rpm"] {
            let command = desktop_entry_command(kind, "/work/dist/app.pkg");
            assert!(
                command.contains("usr/share/applications/*.desktop"),
                "{kind}: {command}"
            );
            // Ein Paket ohne Desktop-Eintrag darf keinen Fehlercode erzeugen.
            assert!(command.ends_with("|| true"), "{kind}: {command}");
        }
    }
}
