//! Shared content verification for `.pkg.tar.zst`, `.deb` and `.rpm`.

use crate::core::container::{BuildConfig, BuildContainer};
use crate::core::resolver::MappingStore;
use std::path::Path;
use std::sync::mpsc::Sender;

pub fn archive_listing_command(kind: &str, path: &str) -> Option<String> {
    match kind {
        "pkg" => Some(format!(
            "tar -tvf '{0}' 2>/dev/null || tar --zstd -tvf '{0}'",
            path
        )),
        "deb" => Some(format!("dpkg-deb -c '{}'", path)),
        "rpm" => Some(format!("rpm -qlp '{}'", path)),
        // An unknown package kind must never turn into an empty command: the
        // caller has to treat it as a failed verification.
        _ => None,
    }
}

/// Package kind from the artifact suffix. Anything else is not a package and
/// must not be verified or executed as a shell command.
fn artifact_kind(path: &str) -> Option<&'static str> {
    if path.ends_with(".pkg.tar.zst") {
        Some("pkg")
    } else if path.ends_with(".deb") {
        Some("deb")
    } else if path.ends_with(".rpm") {
        Some("rpm")
    } else {
        None
    }
}

/// `rpm -qlp` reports no sizes - those come from the package query.
pub fn rpm_size_command(path: &str) -> String {
    format!("rpm -qp --qf '%{{SIZE}}\\n' '{}'", path)
}

/// Splits a listing line into (permissions, size, path).
///
/// `tar -tvf` and `dpkg-deb -c` write
/// `permissions owner/group size date time path`. The columns are padded with
/// spaces, so the path is determined by its position and not by the last
/// token: a symlink ends with `-> target`, a hardlink with `link to target`,
/// and file names may contain spaces.
fn listing_entry(line: &str, kind: &str) -> Option<(String, Option<u64>, String)> {
    if kind == "rpm" {
        // `rpm -qlp` prints only the path.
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
    // The start of the sixth token is the beginning of the path.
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

/// Counts real payload files in the package and ignores pure metadata.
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

/// Returns all files below the standard executable paths.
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
        if prefixes.iter().any(|prefix| path.starts_with(prefix))
            && !path.ends_with('/')
            && !is_shared_library(path)
        {
            paths.push(path.to_string());
        }
    }
    paths
}

/// Counts real program files in the standard executable paths.
pub fn listing_program_files(text: &str, kind: &str) -> usize {
    listing_program_paths(text, kind).len()
}

/// Returns the base names of the program files in lowercase.
/// A shared library is not a program, even when a project drops it into
/// `usr/bin`. A build script that only copied its own libraries there must not
/// count as "the package contains a program" - the empty-package check would
/// otherwise pass and stage build leftovers as a package.
fn is_shared_library(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some((stem, tail)) = name.rsplit_once(".so") else {
        return false;
    };
    let _ = stem;
    tail.is_empty() || tail.chars().all(|c| c == '.' || c.is_ascii_digit())
}

fn listing_program_names(text: &str, kind: &str) -> Vec<String> {
    listing_program_paths(text, kind)
        .iter()
        .filter_map(|path| path.rsplit('/').next())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Shell command that reads the `.desktop` files from a package.
///
/// Packages without a desktop entry are the normal case. `tar` and `cpio`
/// then exit with code 2 ("not found in archive"), which looked like an error
/// in the build logs even though the check succeeded. Therefore every command
/// ends neutrally.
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

/// True for an interpreter, with or without a version suffix (`python3.13`).
fn is_interpreter(name: &str) -> bool {
    const INTERPRETERS: &[&str] = &[
        "python", "perl", "ruby", "java", "node", "nodejs", "electron", "wine", "gjs", "lua",
        "mono", "dotnet", "wish",
    ];
    let base = name
        .trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')
        .trim_end_matches('-');
    INTERPRETERS.contains(&base)
}

/// Reads the program names from the `Exec=` lines of desktop files.
pub fn desktop_exec_names(text: &str) -> Vec<String> {
    // Wrapper programs that do not need to be in the package themselves.
    const WRAPPERS: &[&str] = &["env", "sh", "bash", "dash", "zsh", "exec", "nohup"];
    // An interpreter starts a script from /usr/share; its file name is
    // not a program in the package and must not be checked as one.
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
            interpreter = is_interpreter(&name);
            break;
        }
        if interpreter {
            continue;
        }
        // Entries like `Exec=/bin/sh -c "$SHELL -i -c example-app"` name the
        // actual program only behind the shell. Therefore the first plausible
        // program token is searched for, not just the first token.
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
            if is_interpreter(&name) {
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

/// A package with a desktop entry must contain the binary it names.
///
/// The comparison is against *all* files in the package, not only the
/// standard bin directories: a desktop entry may point to a start script
/// under `/usr/share/...`. With the narrower check such a package was
/// discarded as incomplete even though the file was contained.
fn desktop_binary_missing(listing: &str, kind: &str, desktop_text: &str) -> bool {
    let execs = desktop_exec_names(desktop_text);
    if execs.is_empty() {
        return false;
    }
    let mut names = listing_program_names(listing, kind);
    names.extend(listing_all_names(listing, kind));
    !execs
        .iter()
        .all(|exec| names.iter().any(|program| program == exec))
}

/// Base names of all files in the package (lowercase), without directories.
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

/// Result of the package verification. The caller uses this result to decide
/// whether the next strategy stage is attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyOutcome {
    Ok,
    /// Project compiled, but the package contains no program files.
    NoProgramFiles,
    /// Desktop entry present, but the binary it names is missing.
    MissingDesktopBinary,
    /// Package is empty or consists only of metadata.
    Invalid,
}

/// Verifies all built packages in the container. A package without payload
/// files is removed and triggers the automatic switch to the next strategy.
pub fn verify_built_packages(
    container: &BuildContainer,
    config: &BuildConfig,
    tx: &Sender<crate::core::container::BuildEvent>,
    compiled: bool,
    strategy_label: &str,
    mappings: &mut MappingStore,
) -> VerifyOutcome {
    let Ok(listing) = container.exec("find /work/dist -maxdepth 1 -type f", tx) else {
        // Without a listing nothing can be verified. Passing here would record
        // an unchecked package as valid, so the run counts as failed.
        let _ = tx.send(crate::core::container::BuildEvent::Log(
            "[err] could not list /work/dist - package verification failed".to_string(),
        ));
        return VerifyOutcome::Invalid;
    };
    let mut checked = 0usize;
    let mut invalid: Vec<String> = Vec::new();
    let mut compiled_without_program = false;
    let mut desktop_without_binary = false;
    // Packages of this run that contain files but no program.
    let mut without_program: Vec<String> = Vec::new();
    // At least one package of the run contains a program.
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
        let Some(kind) = artifact_kind(path) else {
            continue;
        };
        checked += 1;
        let Some(command) = archive_listing_command(kind, path) else {
            invalid.push(path.to_string());
            continue;
        };
        let Ok(output) = container.exec(&command, tx) else {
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
        // A contained program is the strongest evidence of a valid package -
        // independent of its size. The size heuristic only applies when no
        // program file is detected.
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
            // May be a subpackage (data, docs, development files). Decide only
            // after the loop: it is an error only if not a single package of
            // this run contains a program.
            without_program.push(path.to_string());
        } else {
            invalid.push(path.to_string());
        }
    }

    if produced_program {
        // Subpackages without a program are normal for split packages.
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
    use super::{archive_listing_command, artifact_kind, desktop_exec_names};

    #[test]
    fn only_known_package_kinds_are_verified() {
        assert_eq!(artifact_kind("/work/dist/app.pkg.tar.zst"), Some("pkg"));
        assert_eq!(artifact_kind("/work/dist/app.deb"), Some("deb"));
        assert_eq!(artifact_kind("/work/dist/app.rpm"), Some("rpm"));
        // An unknown artifact cannot be verified and gets no command at all,
        // so it can never pass as a valid package.
        assert_eq!(artifact_kind("/work/dist/app.zip"), None);
        assert!(archive_listing_command("zip", "/work/dist/app.zip").is_none());
    }

    #[test]
    fn exec_behind_shell_is_detected() {
        let text = "Name=example-app\nExec=/bin/sh -c \"\\$SHELL -i -c example-app\"\n";
        assert_eq!(desktop_exec_names(text), vec!["example-app".to_string()]);

        let console = "Exec=/bin/sh -c \"\\$SHELL -i -c 'example-app --pause-on-exit=if-error'\"\n";
        assert_eq!(desktop_exec_names(console), vec!["example-app".to_string()]);
    }

    #[test]
    fn interpreter_starts_the_actual_program() {
        // A Python/Java start is not a program file in the package.
        assert!(desktop_exec_names("Exec=python3 /usr/share/example/app.py\n").is_empty());
        assert!(desktop_exec_names("Exec=java -jar /usr/share/example/app.jar\n").is_empty());
        assert!(
            desktop_exec_names("Exec=/bin/sh -c \"python3 /usr/share/example/app.py\"\n")
                .is_empty()
        );
    }

    #[test]
    fn versioned_and_further_interpreters_are_recognized() {
        for interpreter in [
            "python3.13",
            "/usr/bin/lua5.4",
            "gjs",
            "nodejs",
            "mono",
            "dotnet",
            "wish8.6",
        ] {
            let text = format!("Exec={interpreter} /usr/share/example/app\n");
            assert!(desktop_exec_names(&text).is_empty(), "{interpreter}");
        }
        assert_eq!(
            desktop_exec_names("Exec=example-app2\n"),
            vec!["example-app2".to_string()]
        );
    }

    #[test]
    fn exec_with_env_and_path_is_detected() {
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

    // Recorded output of real tools: GNU tar 1.35 on a
    // .pkg.tar.zst and dpkg-deb (bsdtar) on a .deb.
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
    fn shared_libraries_in_usr_bin_are_not_programs() {
        // Recorded: a build script copied its ffmpeg libraries into usr/bin,
        // yet the package contained no program.
        let listing = "\
-rwxr-xr-x root/root  100 2026-12-02 09:20 usr/bin/libavcodec.so.61.3.100
-rwxr-xr-x root/root  100 2026-12-02 09:20 usr/bin/libavutil.so.59
-rw-r--r-- root/root  100 2026-12-02 09:20 usr/bin/buildscript.sh
";
        assert_eq!(listing_program_files(listing, "pkg"), 1);
        assert!(is_shared_library("usr/bin/libavcodec.so.61.3.100"));
        assert!(is_shared_library("usr/bin/libfoo.so"));
        assert!(!is_shared_library("usr/bin/example-app"));
        assert!(!is_shared_library("usr/bin/foo.so.backup"));
    }

    #[test]
    fn program_files_are_detected_in_all_formats() {
        // Symlinks count because the target is in the path (`-> target`).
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
    fn size_is_in_the_third_column() {
        let (files, bytes, has_size) = listing_payload_with_size(TAR_LISTING, "pkg", None);
        assert!(has_size, "size must be read from the real column");
        assert_eq!(files, 3);
        assert_eq!(bytes, 1413);
    }

    #[test]
    fn file_name_with_spaces_stays_complete() {
        let (_, _, raw) = listing_entry(
            "-rw-r--r-- root/root 12 2026-11-08 08:20 usr/share/app/data file.txt",
            "pkg",
        )
        .unwrap();
        assert_eq!(raw, "usr/share/app/data file.txt");
    }

    #[test]
    fn metadata_and_directories_do_not_count_as_payload() {
        let (files, _, _) = listing_payload_with_size(TAR_LISTING, "pkg", None);
        assert_eq!(files, 3, "only usr/ files count");
        assert_eq!(listing_program_files(TAR_LISTING, "pkg"), 2);
    }

    #[test]
    fn deb_metadata_alone_is_incomplete() {
        let meta = "\
drwxr-xr-x root/root         0 2026-11-29 13:38 ./
-rw-r--r-- root/root       100 2026-11-29 13:38 ./usr/share/doc/example-app/copyright
";
        assert_eq!(listing_program_files(meta, "deb"), 0);
        assert_eq!(listing_program_files(DEB_LISTING, "deb"), 2);
    }

    #[test]
    fn package_with_desktop_entry_without_binary_is_detected() {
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
        // Every desktop entry needs its program, not just one of them.
        assert!(desktop_binary_missing(
            correct,
            "pkg",
            "Exec=sample-tool\nExec=/usr/bin/missing-tool %u\n"
        ));
        let both = "\
-rwxr-xr-x root/root      1401 2026-11-08 08:20 usr/bin/sample-tool
-rwxr-xr-x root/root      1401 2026-11-08 08:20 usr/bin/other-tool
";
        assert!(!desktop_binary_missing(
            both,
            "pkg",
            "Exec=sample-tool\nExec=other-tool\n"
        ));
    }

    /// Recorded output of `tar -tvf` for a package whose desktop entry points
    /// to a start script under `/usr/share`. The script is contained in the
    /// package and must not count as missing; previously such a package was
    /// discarded as incomplete.
    #[test]
    fn desktop_entry_may_point_to_start_script_under_share() {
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
        // A genuinely missing program remains an error.
        assert!(desktop_binary_missing(
            listing,
            "pkg",
            "Exec=/usr/libexec/example-app-helper\n"
        ));
    }

    #[test]
    fn desktop_command_knows_all_package_formats() {
        for kind in ["pkg", "deb", "rpm"] {
            let command = desktop_entry_command(kind, "/work/dist/app.pkg");
            assert!(
                command.contains("usr/share/applications/*.desktop"),
                "{kind}: {command}"
            );
            // A package without a desktop entry must not produce an error code.
            assert!(command.ends_with("|| true"), "{kind}: {command}");
        }
    }
}
