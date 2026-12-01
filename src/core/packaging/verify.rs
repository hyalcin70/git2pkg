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

/// Zerlegt eine Listing-Zeile in (Rechte, Groesse, Pfad).
///
/// `tar -tvf` und `dpkg-deb -c` schreiben
/// `Rechte Besitzer/Gruppe Groesse Datum Uhrzeit Pfad`. Die Spalten sind mit
/// Leerzeichen aufgefuellt, deshalb wird der Pfad ueber seine Position bestimmt
/// und nicht ueber den letzten Token: ein Symlink endet mit `-> Ziel`, ein
/// Hardlink mit `link to Ziel`, und Dateinamen duerfen Leerzeichen enthalten.
fn listing_entry(line: &str, kind: &str) -> Option<(String, Option<u64>, String)> {
    if kind == "rpm" {
        // `rpm -qlp` gibt nur den Pfad aus.
        let path = line.split_whitespace().next()?;
        return Some((String::new(), None, path.to_string()));
    }
    let mut tokens = line.split_whitespace();
    let flags = tokens.next()?.to_string();
    if !(flags.starts_with('-') || flags.starts_with('l')) {
        return None;
    }
    let _owner = tokens.next()?;
    let size = tokens.next().and_then(|value| value.parse::<u64>().ok());
    let _date = tokens.next()?;
    let _time = tokens.next()?;
    // Beginn des sechsten Tokens ist der Pfadanfang.
    let mut seen = 0usize;
    let mut previous_space = true;
    let mut start = None;
    for (index, ch) in line.char_indices() {
        if ch.is_whitespace() {
            previous_space = true;
            continue;
        }
        if previous_space {
            seen += 1;
            if seen == 6 {
                start = Some(index);
                break;
            }
        }
        previous_space = false;
    }
    let path = &line[start?..];
    let path = path.split(" -> ").next().unwrap_or(path);
    let path = path.split(" link to ").next().unwrap_or(path);
    Some((flags, size, path.trim_end().to_string()))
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
        "usr/games/",
        "usr/libexec/",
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
        let Some((_, size, raw_path)) = listing_entry(line, kind) else {
            continue;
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
    let prefixes = [
        "usr/bin/",
        "usr/local/bin/",
        "bin/",
        "usr/sbin/",
        "usr/local/sbin/",
        "usr/games/",
        "usr/libexec/",
        "usr/local/libexec/",
        "opt/",
    ];
    let mut paths = Vec::new();
    for line in text.lines() {
        let Some((_, _, raw)) = listing_entry(line, kind) else {
            continue;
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
    // Ein Interpreter startet ein Skript aus /usr/share; dessen Dateiname ist
    // kein Programm im Paket und darf nicht als solches geprueft werden.
    const INTERPRETERS: &[&str] = &[
        "python", "python3", "perl", "ruby", "java", "node", "electron", "wine",
    ];
    let mut names = Vec::new();
    for line in text.lines() {
        let Some(value) = line.trim().strip_prefix("Exec=") else {
            continue;
        };
        let mut interpreter = false;
        for raw in value.split_whitespace() {
            let token = raw
                .trim_matches(|c| c == '"' || c == '\'')
                .trim_start_matches('\\');
            if token == "env" || token.contains('=') {
                continue;
            }
            let name = Path::new(token)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(token)
                .to_ascii_lowercase();
            interpreter = INTERPRETERS.contains(&name.as_str());
            break;
        }
        if interpreter {
            continue;
        }
        // Eintraege wie `Exec=/bin/sh -c "$SHELL -i -c example-app"` nennen das
        // eigentliche Programm erst hinter der Shell. Deshalb wird der erste
        // plausible Programmtoken gesucht, nicht nur der erste Token.
        let mut found: Option<String> = None;
        let mut interpreted = false;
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
            if INTERPRETERS.contains(&name.as_str()) {
                interpreted = true;
                break;
            }
            found = Some(name);
            break;
        }
        if interpreted {
            continue;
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
///
/// Verglichen wird gegen *alle* Dateien im Paket, nicht nur gegen die
/// Standard-Bin-Verzeichnisse: ein Desktop-Eintrag darf auf ein Startskript
/// unter `/usr/share/...` zeigen. Mit der engeren Pruefung wurde ein solches
/// Paket als unvollstaendig verworfen, obwohl die Datei enthalten war.
fn desktop_binary_missing(listing: &str, kind: &str, desktop_text: &str) -> bool {
    let execs = desktop_exec_names(desktop_text);
    if execs.is_empty() {
        return false;
    }
    let mut names = listing_program_names(listing, kind);
    names.extend(listing_all_names(listing, kind));
    !execs
        .iter()
        .any(|exec| names.iter().any(|program| program == exec))
}

/// Basisnamen aller Dateien im Paket (Kleinschreibung), ohne Verzeichnisse.
fn listing_all_names(text: &str, kind: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in text.lines() {
        let Some((_, _, raw)) = listing_entry(line, kind) else {
            continue;
        };
        let path = raw.trim_start_matches("./").trim_start_matches('/');
        if path.is_empty() || path.ends_with('/') {
            continue;
        }
        if let Some(name) = path.rsplit('/').next() {
            names.push(name.to_ascii_lowercase());
        }
    }
    names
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
    fn interpreter_startet_das_eigentliche_programm() {
        // Ein Python-/Java-Start ist keine Programmdatei im Paket.
        assert!(desktop_exec_names("Exec=python3 /usr/share/example/app.py\n").is_empty());
        assert!(desktop_exec_names("Exec=java -jar /usr/share/example/app.jar\n").is_empty());
        assert!(
            desktop_exec_names("Exec=/bin/sh -c \"python3 /usr/share/example/app.py\"\n")
                .is_empty()
        );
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

    // Aufgezeichnete Ausgaben echter Werkzeuge: GNU tar 1.35 auf einem
    // .pkg.tar.zst und dpkg-deb (bsdtar) auf einem .deb.
    const TAR_LISTING: &str = "\
-rw-r--r-- root/root      6443 2026-11-08 08:20 .BUILDINFO
-rw-r--r-- root/root       776 2026-11-08 08:20 .MTREE
-rw-r--r-- root/root       520 2026-11-08 08:20 .PKGINFO
drwxr-xr-x root/root         0 2026-11-08 08:20 usr/
drwxr-xr-x root/root         0 2026-11-08 08:20 usr/bin/
-rwxr-xr-x root/root      1401 2026-11-08 08:20 usr/bin/example-app
lrwxrwxrwx root/root         0 2026-11-08 08:20 usr/bin/example-link -> example-app
-rw-r--r-- root/root        12 2026-11-08 08:20 usr/share/example-app/data file.txt
";
    const DEB_LISTING: &str = "\
drwxr-xr-x root/root         0 2026-11-29 13:38 ./
drwxr-xr-x root/root         0 2026-11-29 13:38 ./usr/
drwxr-xr-x root/root         0 2026-11-29 13:38 ./usr/bin/
-rwxr-xr-x root/root        10 2026-11-29 13:38 ./usr/bin/example-app
lrwxrwxrwx root/root         0 2026-11-29 13:38 ./usr/bin/example-link -> example-app
";

    #[test]
    fn programmdateien_werden_in_allen_formaten_erkannt() {
        // Symlinks zaehlen mit, weil das Ziel im Pfad steht (`-> ziel`).
        assert_eq!(listing_program_files(TAR_LISTING, "pkg"), 2);
        assert_eq!(listing_program_files(DEB_LISTING, "deb"), 2);
        assert_eq!(
            listing_program_files("/usr/bin/example-app\n/usr/share/doc/x\n", "rpm"),
            1
        );
        assert_eq!(
            listing_program_files("/usr/share/sample/data.txt\n", "rpm"),
            0
        );
    }

    #[test]
    fn groesse_steht_in_der_dritten_spalte() {
        let (files, bytes, has_size) = listing_payload_with_size(TAR_LISTING, "pkg", None);
        assert!(
            has_size,
            "Groesse muss aus der echten Spalte gelesen werden"
        );
        assert_eq!(files, 3);
        assert_eq!(bytes, 1413);
    }

    #[test]
    fn dateiname_mit_leerzeichen_bleibt_vollstaendig() {
        let (_, _, raw) = listing_entry(
            "-rw-r--r-- root/root 12 2026-11-08 08:20 usr/share/app/data file.txt",
            "pkg",
        )
        .unwrap();
        assert_eq!(raw, "usr/share/app/data file.txt");
    }

    #[test]
    fn metadaten_und_verzeichnisse_zaehlen_nicht_als_inhalt() {
        let (files, _, _) = listing_payload_with_size(TAR_LISTING, "pkg", None);
        assert_eq!(files, 3, "nur usr/-Dateien zaehlen");
        assert_eq!(listing_program_files(TAR_LISTING, "pkg"), 2);
    }

    #[test]
    fn deb_metadaten_alleine_sind_unvollstaendig() {
        let meta = "\
drwxr-xr-x root/root         0 2026-11-29 13:38 ./
-rw-r--r-- root/root       100 2026-11-29 13:38 ./usr/share/doc/example-app/copyright
";
        assert_eq!(listing_program_files(meta, "deb"), 0);
        assert_eq!(listing_program_files(DEB_LISTING, "deb"), 2);
    }

    #[test]
    fn paket_mit_desktop_eintrag_ohne_binary_wird_erkannt() {
        let wrong = "\
-rwxr-xr-x root/root      1401 2026-11-08 08:20 usr/bin/other-tool
-rw-r--r-- root/root       120 2026-11-08 08:20 usr/share/applications/sample-tool.desktop
";
        assert!(desktop_binary_missing(wrong, "pkg", "Exec=sample-tool\n"));

        let correct = "\
-rwxr-xr-x root/root      1401 2026-11-08 08:20 usr/bin/sample-tool
-rw-r--r-- root/root       120 2026-11-08 08:20 usr/share/applications/sample-tool.desktop
";
        assert!(!desktop_binary_missing(
            correct,
            "pkg",
            "Exec=sample-tool\n"
        ));
        assert!(!desktop_binary_missing("/usr/bin/sample-tool\n", "pkg", ""));
    }

    /// Aufgezeichnete Ausgabe von `tar -tvf` fuer ein Paket, dessen
    /// Desktop-Eintrag auf ein Startskript unter `/usr/share` zeigt. Das
    /// Skript ist im Paket enthalten und darf nicht als fehlend gelten; vorher
    /// wurde ein solches Paket als unvollstaendig verworfen.
    #[test]
    fn desktop_eintrag_darf_auf_startskript_unter_share_zeigen() {
        let listing = "\
drwxr-xr-x root/root         0 2026-12-01 20:55 ./usr/
drwxr-xr-x root/root         0 2026-12-01 20:55 ./usr/bin/
-rwxr-xr-x root/root         1 2026-12-01 20:55 ./usr/bin/example-app
drwxr-xr-x root/root         0 2026-12-01 20:55 ./usr/share/example/
-rwxr-xr-x root/root        10 2026-12-01 20:55 ./usr/share/example/example-app.sh
-rw-r--r-- root/root        36 2026-12-01 20:55 ./usr/share/applications/example-app.desktop
";
        assert!(!desktop_binary_missing(
            listing,
            "pkg",
            "Exec=/usr/share/example/example-app.sh\n"
        ));
        // Ein wirklich fehlendes Programm bleibt ein Fehler.
        assert!(desktop_binary_missing(
            listing,
            "pkg",
            "Exec=/usr/libexec/example-app-helper\n"
        ));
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
