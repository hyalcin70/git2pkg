//! Laufzeitabhaengigkeiten eines Python-Projekts.
//!
//! `pyproject.toml` nennt die Python-Distributionen (PEP 508). Sie werden
//! ueber `assets/python_packages.json` und eine Namenskonvention auf
//! Distributionspakete abgebildet. Es wird nichts aus PyPI installiert: die
//! Pakete kommen aus der Distribution, damit sie mit dem System-Python
//! zusammenpassen.

use crate::core::distro::DistroFamily;
use std::collections::BTreeMap;
use std::path::Path;

const PYTHON_PACKAGES: &str = include_str!("../../assets/python_packages.json");

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PythonDependencies {
    /// Harte Laufzeitabhaengigkeiten als Distributionspakete.
    pub required: Vec<String>,
    /// Schwere/optionale Abhaengigkeiten (Arch: optdepends, Debian/RPM: weak).
    pub optional: Vec<String>,
    /// Namen ohne Distributionspaket oder mit fremdem Marker.
    pub skipped: Vec<String>,
    /// Verteilungen ohne Distributionspaket, die ins Paket gebundelt werden.
    pub vendor: Vec<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct Table {
    #[serde(default)]
    optional: Vec<String>,
    #[serde(default)]
    vendor: Vec<String>,
    #[serde(default)]
    native: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    #[serde(default)]
    extras: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    #[serde(flatten)]
    families: BTreeMap<String, BTreeMap<String, Vec<String>>>,
}

/// Liest `pyproject.toml` aus dem Projekt und bildet die Abhaengigkeiten ab.
pub fn runtime_dependencies(src: &Path, family: &DistroFamily) -> PythonDependencies {
    let Ok(text) = std::fs::read_to_string(src.join("pyproject.toml")) else {
        return PythonDependencies::default();
    };
    runtime_dependencies_from_pyproject(&text, family)
}

pub fn runtime_dependencies_from_pyproject(
    text: &str,
    family: &DistroFamily,
) -> PythonDependencies {
    let table: Table = serde_json::from_str(PYTHON_PACKAGES).unwrap_or_default();
    let family_key = match family {
        DistroFamily::Arch => "arch",
        DistroFamily::Debian => "debian",
        DistroFamily::Fedora => "fedora",
        DistroFamily::Suse => "suse",
        DistroFamily::Unknown => return PythonDependencies::default(),
    };
    let overrides = table.families.get(family_key);
    let mut result = PythonDependencies::default();
    let Some(project) = toml_section(text, "project") else {
        return result;
    };
    for requirement in toml_array(project, "dependencies") {
        let Some((name, extras, marker)) = parse_requirement(&requirement) else {
            continue;
        };
        if marker_is_foreign(&marker) {
            continue;
        }
        let mut distributions = vec![name.clone()];
        for extra in extras {
            if let Some(expanded) = table.extras.get(&name).and_then(|entry| entry.get(&extra)) {
                distributions.extend(expanded.iter().cloned());
            }
        }
        for distribution in distributions {
            let distribution = normalize(&distribution);
            let optional = table
                .optional
                .iter()
                .any(|name| normalize(name) == distribution);
            let packages = match overrides.and_then(|entry| entry.get(&distribution)) {
                Some(list) => list.clone(),
                None => conventional(&distribution, family_key),
            };
            if packages.is_empty() {
                if table
                    .vendor
                    .iter()
                    .any(|name| normalize(name) == distribution)
                {
                    // Kein Distributionspaket: die Verteilung selbst ins Paket
                    // legen. pip bekommt den Original-Spec (ohne Marker).
                    let spec = requirement
                        .split(';')
                        .next()
                        .unwrap_or(&requirement)
                        .trim()
                        .to_string();
                    push_unique(&mut result.vendor, spec);
                    if let Some(natives) = table
                        .native
                        .get(family_key)
                        .and_then(|m| m.get(&distribution))
                    {
                        for native in natives {
                            if valid_package_name(native) {
                                push_unique(&mut result.required, native.clone());
                            }
                        }
                    }
                    continue;
                }
                push_unique(&mut result.skipped, distribution);
                continue;
            }
            for package in packages {
                if !valid_package_name(&package) {
                    continue;
                }
                if optional {
                    push_unique(&mut result.optional, package);
                } else {
                    push_unique(&mut result.required, package);
                }
            }
        }
    }
    result
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// PEP 503: Kleinschreibung, `-`, `_` und `.` werden zu einem Bindestrich.
fn normalize(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

fn conventional(name: &str, family: &str) -> Vec<String> {
    match family {
        "arch" => vec![format!("python-{name}")],
        "debian" | "fedora" | "suse" => vec![format!("python3-{name}")],
        _ => Vec::new(),
    }
}

fn valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 120
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "._+-".contains(ch))
        && !name.starts_with('-')
}

/// Liefert den Inhalt eines TOML-Abschnitts ohne die Kopfzeile.
fn toml_section<'a>(text: &'a str, header: &str) -> Option<&'a str> {
    let start = text.find(&format!("[{header}]"))?;
    let body = &text[start + header.len() + 2..];
    match body.find("\n[") {
        Some(end) => Some(&body[..end]),
        None => Some(body),
    }
}

/// Liest ein String-Array (`key = [ "a", "b" ]`) aus einem TOML-Abschnitt.
/// Klammern innerhalb von Anfuehrungszeichen (z. B. `uvicorn[standard]`)
/// beenden das Array nicht.
fn toml_array(section: &str, key: &str) -> Vec<String> {
    let needle = format!("{key} = [");
    let Some((start, _)) = section.match_indices(&needle).find(|(offset, _)| {
        let line_start = section[..*offset].rfind('\n').map(|i| i + 1).unwrap_or(0);
        section[line_start..*offset].trim().is_empty()
    }) else {
        return Vec::new();
    };
    let mut values = Vec::new();
    let mut current = String::new();
    let mut in_string = false;
    let mut escaped = false;
    let mut in_comment = false;
    for ch in section[start + needle.len()..].chars() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            continue;
        }
        if in_string {
            if escaped {
                current.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                values.push(std::mem::take(&mut current));
                in_string = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '#' => in_comment = true,
            ']' => break,
            _ => {}
        }
    }
    values
}

/// Zerlegt eine PEP-508-Abhaengigkeit in Name, Extras und Marker.
fn parse_requirement(requirement: &str) -> Option<(String, Vec<String>, String)> {
    let (left, marker) = match requirement.split_once(';') {
        Some((left, marker)) => (left.trim(), marker.trim().to_string()),
        None => (requirement.trim(), String::new()),
    };
    let name_end = left
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || "._-".contains(ch)))
        .unwrap_or(left.len());
    let name = normalize(&left[..name_end]);
    if name.is_empty() {
        return None;
    }
    let mut extras = Vec::new();
    if let (Some(open), Some(close)) = (left.find('['), left.find(']')) {
        if close > open {
            for extra in left[open + 1..close].split(',') {
                let extra = extra.trim();
                if !extra.is_empty() {
                    extras.push(extra.to_ascii_lowercase());
                }
            }
        }
    }
    Some((name, extras, marker))
}

/// Marker, die auf einem Linux-Ziel nie gelten. `!= 'win32'` bleibt gueltig.
fn marker_is_foreign(marker: &str) -> bool {
    let marker = marker.to_ascii_lowercase();
    if marker.is_empty() {
        return false;
    }
    if marker.contains("extra ==") || marker.contains("extra==") {
        return true;
    }
    let foreign_platform = marker.contains("sys_platform == 'win32'")
        || marker.contains("sys_platform == \"win32\"")
        || marker.contains("sys_platform == 'darwin'")
        || marker.contains("sys_platform == \"darwin\"")
        || marker.contains("platform_system == \"windows\"")
        || marker.contains("platform_system == 'windows'")
        || marker.contains("platform_system == \"darwin\"")
        || marker.contains("platform_system == 'darwin'");
    foreign_platform && !marker.contains("linux")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deps(text: &str, family: DistroFamily) -> PythonDependencies {
        runtime_dependencies_from_pyproject(text, &family)
    }

    #[test]
    fn liest_abhaengigkeiten_und_filtert_fremde_marker() {
        let text = r#"
[project]
name = "example"
dependencies = [
  "Example-Lib>=1.0",
  "example-tool[standard]>=2; sys_platform == 'linux'",
  "example-win; sys_platform == 'win32'",
  "example-darwin; sys_platform == 'darwin'",
]
"#;
        let found = deps(text, DistroFamily::Arch);
        assert!(found.required.contains(&"python-example-lib".to_string()));
        assert!(found.required.contains(&"python-example-tool".to_string()));
        assert!(!found
            .required
            .iter()
            .any(|pkg| pkg.contains("win") || pkg.contains("darwin")));
    }

    #[test]
    fn ueberschreibt_bekannte_distributionen() {
        let text = "[project]\ndependencies = [\"PySide6>=6.5\"]\n";
        assert_eq!(
            deps(text, DistroFamily::Arch).required,
            vec!["pyside6".to_string()]
        );
        assert_eq!(
            deps(text, DistroFamily::Debian).required,
            vec![
                "python3-pyside6.qtcore".to_string(),
                "python3-pyside6.qtgui".to_string(),
                "python3-pyside6.qtwidgets".to_string()
            ]
        );
    }

    #[test]
    fn optionale_abhaengigkeiten_und_extras() {
        let text =
            "[project]\ndependencies = [\"nvidia-ml-py>=11\", \"uvicorn[standard]>=0.20\", \"sounddevice>=0.4\"]\n";
        let arch = deps(text, DistroFamily::Arch);
        assert!(arch.optional.contains(&"python-nvidia-ml-py".to_string()));
        assert!(arch.required.contains(&"uvicorn".to_string()));
        assert!(arch.required.contains(&"python-websockets".to_string()));
        assert!(arch.vendor.contains(&"sounddevice>=0.4".to_string()));
        assert!(arch.required.contains(&"portaudio".to_string()));
        let debian = deps(text, DistroFamily::Debian);
        assert!(debian.optional.contains(&"python3-pynvml".to_string()));
        assert!(debian.optional.contains(&"python3-sounddevice".to_string()));
    }

    #[test]
    fn vendort_verteilungen_ohne_distributionspaket() {
        let text = "[project]\ndependencies = [\"sounddevice>=0.4.6\"]\n";
        let arch = deps(text, DistroFamily::Arch);
        assert_eq!(arch.vendor, vec!["sounddevice>=0.4.6".to_string()]);
        assert!(arch.required.contains(&"portaudio".to_string()));
        assert!(!arch.skipped.contains(&"sounddevice".to_string()));
        let debian = deps(text, DistroFamily::Debian);
        assert!(debian.vendor.is_empty());
        assert!(debian.optional.contains(&"python3-sounddevice".to_string()));
    }

    #[test]
    fn ignoriert_kommentare_im_abhaengigkeitsarray() {
        let text = "[project]\ndependencies = [\n  # (\"none_dealloc: deallocating\")\n  \"example-lib>=1\",\n  # ]\n  \"example-extra>=2\",\n]\n";
        let found = deps(text, DistroFamily::Arch);
        assert_eq!(
            found.required,
            vec![
                "python-example-lib".to_string(),
                "python-example-extra".to_string()
            ]
        );
    }

    #[test]
    fn ignoriert_optional_dependency_gruppen() {
        let text = "[project]\ndependencies = [\"example-lib; extra == 'docs'\"]\n[project.optional-dependencies]\ndocs = [\"example-doc\"]\n";
        assert!(deps(text, DistroFamily::Arch).required.is_empty());
    }
}
