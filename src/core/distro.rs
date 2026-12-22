//! Detection of the host distribution from /etc/os-release.
//! Pure, deterministic logic without network and external processes.

use std::fs;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DistroFamily {
    Arch,
    Debian,
    Fedora,
    Suse,
    Unknown,
}

/// Package target the user can choose. `Auto` always means the host distro.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetDistro {
    Auto,
    Arch,
    Debian,
    Ubuntu,
    Fedora,
    Suse,
}

/// Result of `--target=...`: family plus optional container image.
///
/// `debian:13` and `ubuntu:24.04` pin a release explicitly; without a tag the
/// family default stays (`latest`). Unknown repositories are rejected so that
/// a wrong image is never built silently.
pub fn parse_target(value: &str) -> Option<(TargetDistro, Option<String>)> {
    let value = value.trim();
    if value.is_empty() {
        return Some((TargetDistro::Auto, None));
    }
    let Some((repo, tag)) = value.rsplit_once(':') else {
        // `opensuse/tumbleweed` is a complete image without a tag: the last
        // path segment names the distribution.
        if let Some((prefix, name)) = value.rsplit_once('/') {
            if !valid_image_part(prefix, "/") || !valid_image_part(name, "") {
                return None;
            }
            let distro = target_family_for_repo(name)?;
            return Some((distro, Some(value.to_string())));
        }
        // A bare value is a family key. Anything else must not fall back to the
        // host silently: an unknown string used to become `Auto`, so
        // `--target=opensuse/tumbleweed` built for the host distribution.
        let distro = TargetDistro::from_key(value);
        if matches!(distro, TargetDistro::Auto) && !value.eq_ignore_ascii_case("auto") {
            return None;
        }
        return Some((distro, None));
    };
    if !valid_image_part(repo, "/") || !valid_image_part(tag, "") {
        return None;
    }
    let family_repo = repo.rsplit('/').next().unwrap_or(repo);
    let distro = target_family_for_repo(family_repo)?;
    Some((distro, Some(format!("{}:{}", repo, tag))))
}

/// Family of a container image repository name, including common derivatives
/// that publish official images.
fn target_family_for_repo(repo: &str) -> Option<TargetDistro> {
    Some(match repo.to_ascii_lowercase().as_str() {
        "debian" | "mint" | "linuxmint" => TargetDistro::Debian,
        "ubuntu" => TargetDistro::Ubuntu,
        "fedora" | "almalinux" | "rocky" | "rockylinux" | "rhel" | "centos" | "oraclelinux"
        | "ubi" => TargetDistro::Fedora,
        "leap" | "tumbleweed" | "slowroll" | "opensuse" | "suse" => TargetDistro::Suse,
        "arch" | "archlinux" | "manjaro" | "endeavouros" | "cachyos" => TargetDistro::Arch,
        _ => return None,
    })
}

/// Container images offered in the target release picker, with a label that
/// names the popular derivatives each image also serves.
/// Releases below these versions are outside the tested support matrix.
/// A target at or above the floor builds normally; an older one only gets a
/// warning - the build still runs, it may just fail on the old toolchain.
fn release_below(image: &str, floor_major: u32, floor_minor: u32) -> bool {
    let Some((_, version)) = image.rsplit_once(':') else {
        return false;
    };
    let mut parts = version
        .split('.')
        .filter_map(|part| part.parse::<u32>().ok());
    let Some(major) = parts.next() else {
        return false;
    };
    let minor = parts.next().unwrap_or(0);
    (major, minor) < (floor_major, floor_minor)
}

/// True when the image tag names a release older than the tested matrix.
/// Tagless images (`archlinux:latest`, `opensuse/tumbleweed`) and unknown
/// names never warn: there is no version to compare.
/// The image the build will actually use: an explicit field wins, otherwise
/// the family default follows the host.
pub fn effective_image(host: &DistroInfo, target: TargetDistro, image: &str) -> String {
    let trimmed = image.trim();
    if !trimmed.is_empty() {
        trimmed.to_string()
    } else {
        target.info(host).base_image
    }
}

pub fn outside_support_matrix(image: &str) -> bool {
    let name = image
        .rsplit_once(':')
        .map(|(name, _)| name)
        .unwrap_or(image);
    match name {
        "debian" => release_below(image, 13, 0),
        "ubuntu" => release_below(image, 24, 4),
        "fedora" => release_below(image, 44, 0),
        "opensuse/leap" => release_below(image, 16, 0),
        _ => false,
    }
}

pub fn target_presets() -> &'static [(&'static str, &'static str)] {
    &[
        ("debian:13", "Debian 13 Trixie / MX Linux"),
        ("ubuntu:24.04", "Ubuntu 24.04 LTS / Linux Mint 22 / Pop!_OS"),
        ("ubuntu:26.10", "Ubuntu 26.10"),
        ("fedora:45", "Fedora 45"),
        ("almalinux:9", "AlmaLinux 9 / Rocky Linux / RHEL 9"),
        ("opensuse/leap:16.1", "openSUSE Leap 16.1"),
        ("opensuse/tumbleweed", "openSUSE Tumbleweed / Slowroll"),
        (
            "archlinux:latest",
            "Arch Linux / CachyOS / Manjaro / EndeavourOS",
        ),
    ]
}

/// Label of a known image; an image that is not in the list keeps its tag.
pub fn target_image_label(image: &str) -> &str {
    target_presets()
        .iter()
        .find(|(candidate, _)| *candidate == image)
        .map(|(_, label)| *label)
        .unwrap_or(image)
}

/// Allowed characters of an image repository or tag.
fn valid_image_part(value: &str, extra: &str) -> bool {
    !value.is_empty()
        && value.len() <= 120
        && value.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' || extra.contains(ch)
        })
}

impl TargetDistro {
    pub fn from_key(key: &str) -> Self {
        match key.to_ascii_lowercase().as_str() {
            "arch" | "archlinux" | "cachyos" => Self::Arch,
            "debian" | "deb" => Self::Debian,
            "ubuntu" | "mint" | "linuxmint" => Self::Ubuntu,
            "fedora" | "rhel" => Self::Fedora,
            "suse" | "opensuse" => Self::Suse,
            _ => Self::Auto,
        }
    }

    #[allow(dead_code)]
    pub fn key(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Arch => "arch",
            Self::Debian => "debian",
            Self::Ubuntu => "ubuntu",
            Self::Fedora => "fedora",
            Self::Suse => "opensuse",
        }
    }

    pub fn family(&self, host: &DistroFamily) -> DistroFamily {
        match self {
            Self::Auto => host.clone(),
            Self::Arch => DistroFamily::Arch,
            Self::Debian | Self::Ubuntu => DistroFamily::Debian,
            Self::Fedora => DistroFamily::Fedora,
            Self::Suse => DistroFamily::Suse,
        }
    }

    /// Effective container distro including base image and package manager.
    pub fn info(&self, host: &DistroInfo) -> DistroInfo {
        match self {
            Self::Auto => host.clone(),
            Self::Ubuntu => {
                let mut info = DistroInfo::for_ubuntu();
                // Ubuntu and every derivative pinned to an Ubuntu release.
                if host.base_image.starts_with("ubuntu:") {
                    info.base_image = host.base_image.clone();
                }
                info
            }
            other => {
                let family = other.family(&host.family);
                let mut info = DistroInfo::for_family(family.clone());
                // Keeping the host's pinned image is only correct when the
                // chosen target names the same concrete distribution, not just
                // the same family: `--target=debian` on Ubuntu must keep
                // Debian's image, `--target=fedora` on AlmaLinux is not Fedora.
                let host_id = host.id.to_ascii_lowercase();
                let same_distribution = match other {
                    Self::Arch => host.family == DistroFamily::Arch,
                    Self::Debian => host_id == "debian",
                    Self::Fedora => host_id == "fedora",
                    Self::Suse => host_id.starts_with("opensuse"),
                    Self::Auto | Self::Ubuntu => false,
                };
                if same_distribution && !host.base_image.is_empty() {
                    info.base_image = host.base_image.clone();
                }
                info
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct DistroInfo {
    pub name: String,
    pub id: String,
    pub family: DistroFamily,
    pub base_image: String,
    pub package_manager: String,
    pub search_command: String,
}

impl DistroInfo {
    pub fn detect() -> Self {
        let content = fs::read_to_string("/etc/os-release")
            .or_else(|_| fs::read_to_string("/usr/lib/os-release"))
            .unwrap_or_default();
        let mut info = Self::from_os_release(&content);
        // The build image follows the host version: a package built against a
        // newer glibc cannot be installed on the host (Mint 22.3 = Ubuntu
        // 24.04, not ubuntu:latest).
        if let Some(image) = pinned_image(&content, upstream_ubuntu_version().as_deref()) {
            info.base_image = image;
        }
        info
    }

    /// Synthetic Ubuntu target for `--target=ubuntu` on non-Ubuntu hosts.
    pub fn for_ubuntu() -> Self {
        Self::from_os_release("ID=ubuntu\nNAME=\"Ubuntu\"\nID_LIKE=debian\n")
    }

    /// Synthetic distro info for an explicit target (cross build).
    pub fn for_family(family: DistroFamily) -> Self {
        let os_release = match family {
            DistroFamily::Arch => "ID=arch\nNAME=\"Arch Linux\"\n",
            DistroFamily::Debian => "ID=debian\nNAME=\"Debian\"\nID_LIKE=debian\n",
            DistroFamily::Fedora => "ID=fedora\nNAME=\"Fedora\"\n",
            DistroFamily::Suse => "ID=opensuse\nNAME=\"openSUSE\"\n",
            DistroFamily::Unknown => "",
        };
        let mut info = Self::from_os_release(os_release);
        if info.family != family && family != DistroFamily::Unknown {
            info.family = family.clone();
        }
        info
    }

    pub fn from_os_release(content: &str) -> Self {
        let mut id = String::new();
        let mut name = String::new();
        let mut id_like: Vec<String> = Vec::new();

        for line in content.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("ID=") {
                id = unquote(v);
            } else if let Some(v) = line.strip_prefix("NAME=") {
                name = unquote(v);
            } else if let Some(v) = line.strip_prefix("ID_LIKE=") {
                id_like = unquote(v).split_whitespace().map(str::to_string).collect();
            }
        }

        let family = classify(&id, &id_like);
        let (base_image, package_manager, search_command) = match family {
            DistroFamily::Arch => ("archlinux:latest", "pacman", "pacman -Fq"),
            DistroFamily::Debian => (
                if id == "debian" {
                    "debian:stable-slim"
                } else {
                    "ubuntu:latest"
                },
                "apt",
                "apt-file search",
            ),
            DistroFamily::Fedora => ("fedora:latest", "dnf", "dnf provides"),
            DistroFamily::Suse => ("opensuse/leap:latest", "zypper", "zypper se --provides"),
            // An unsupported host must not be mapped to a foreign family
            // silently: the build aborts with `err_unsupported_distro` instead
            // of running in a container of a different distribution.
            DistroFamily::Unknown => ("", "", ""),
        };

        Self {
            name: if name.is_empty() { id.clone() } else { name },
            id,
            family,
            base_image: base_image.to_string(),
            package_manager: package_manager.to_string(),
            search_command: search_command.to_string(),
        }
    }

    /// Human readable name for messages; never empty.
    pub fn label(&self) -> &str {
        if !self.name.is_empty() {
            &self.name
        } else if !self.id.is_empty() {
            &self.id
        } else {
            "unknown"
        }
    }
}

/// Short form for `DistroInfo::detect`.
pub fn detect_distro() -> DistroInfo {
    DistroInfo::detect()
}

fn unquote(value: &str) -> String {
    value
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .to_string()
}

fn classify(id: &str, id_like: &[String]) -> DistroFamily {
    let id = id.to_lowercase();
    let likes: Vec<String> = id_like.iter().map(|s| s.to_lowercase()).collect();

    if id == "arch" || id == "cachyos" || id == "manjaro" || likes.iter().any(|x| x == "arch") {
        DistroFamily::Arch
    } else if id == "ubuntu"
        || id == "debian"
        || id == "linuxmint"
        || id == "pop"
        || likes.iter().any(|x| x == "debian" || x == "ubuntu")
    {
        DistroFamily::Debian
    } else if id == "opensuse"
        || id == "opensuse-leap"
        || id == "opensuse-tumbleweed"
        || id == "sles"
        || id == "sles_sap"
        || likes.iter().any(|x| x == "suse" || x == "opensuse")
    {
        DistroFamily::Suse
    } else if id == "fedora"
        || id == "rhel"
        || id == "centos"
        || id == "rocky"
        || id == "almalinux"
        || likes.iter().any(|x| x == "fedora" || x == "rhel")
    {
        DistroFamily::Fedora
    } else {
        DistroFamily::Unknown
    }
}

/// Value of a key from a `key=value` file (os-release, lsb-release).
fn release_value(content: &str, key: &str) -> Option<String> {
    content.lines().find_map(|line| {
        let line = line.trim();
        let rest = line.strip_prefix(key)?;
        let value = rest.strip_prefix('=')?;
        let value = unquote(value).trim().to_string();
        if value.is_empty() {
            None
        } else {
            Some(value)
        }
    })
}

/// Reads the Ubuntu base version of Mint (`/etc/upstream-release/lsb-release`).
fn upstream_ubuntu_version() -> Option<String> {
    let content = fs::read_to_string("/etc/upstream-release/lsb-release").ok()?;
    release_value(&content, "DISTRIB_RELEASE")
}

/// Image tag matching the host distribution and version.
///
/// Rolling-release distributions stay on `latest`; fixed releases are pinned
/// to their own version so the build sees the same glibc and the same library
/// versions as the host.
fn ubuntu_codename_version(codename: &str) -> Option<String> {
    Some(
        match codename.to_ascii_lowercase().as_str() {
            "jammy" => "22.04",
            "noble" => "24.04",
            "oracular" => "24.10",
            "plucky" => "25.04",
            "questing" => "25.10",
            "resolute" => "26.04",
            _ => return None,
        }
        .to_string(),
    )
}

fn ubuntu_base_version(os_release: &str, upstream_version: Option<&str>) -> Option<String> {
    if let Some(version) = upstream_version
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(version.to_string());
    }
    if let Some(version) = release_value(os_release, "VERSION_ID")
        .filter(|value| value.contains('.') && value.starts_with(|c: char| c.is_ascii_digit()))
    {
        return Some(version);
    }
    release_value(os_release, "UBUNTU_CODENAME")
        .and_then(|codename| ubuntu_codename_version(&codename))
}

fn pinned_image(os_release: &str, upstream_version: Option<&str>) -> Option<String> {
    let id = release_value(os_release, "ID")?.to_ascii_lowercase();
    let version = release_value(os_release, "VERSION_ID");
    match id.as_str() {
        "debian" => version
            .filter(|value| value.chars().next().is_some_and(|c| c.is_ascii_digit()))
            .map(|value| format!("debian:{value}")),
        "ubuntu" => version.map(|value| format!("ubuntu:{value}")),
        // Mint and Pop!_OS are Ubuntu-based and have no images of their own.
        "linuxmint" | "lmde" => {
            let version = upstream_version
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    release_value(os_release, "UBUNTU_CODENAME")
                        .and_then(|codename| ubuntu_codename_version(&codename))
                })?;
            Some(format!("ubuntu:{version}"))
        }
        "pop" => {
            ubuntu_base_version(os_release, upstream_version).map(|value| format!("ubuntu:{value}"))
        }
        "fedora" => version.map(|value| format!("fedora:{value}")),
        "almalinux" | "rocky" | "rhel" | "centos" | "oraclelinux" => version
            .and_then(|value| value.split('.').next().map(str::to_string))
            .filter(|major| !major.is_empty() && major.chars().all(|ch| ch.is_ascii_digit()))
            .map(|major| match id.as_str() {
                "almalinux" => format!("almalinux:{major}"),
                "oraclelinux" => format!("oraclelinux:{major}"),
                "rocky" => format!("rockylinux:{major}"),
                "centos" => format!("quay.io/centos/centos:stream{major}"),
                "rhel" => format!("registry.access.redhat.com/ubi{major}/ubi"),
                _ => unreachable!(),
            }),
        "opensuse-leap" | "opensuse" => version
            .filter(|value| value.chars().next().is_some_and(|c| c.is_ascii_digit()))
            .map(|value| format!("opensuse/leap:{value}")),
        // Rolling release with its own image: the family default (Leap) would
        // build against older libraries than the host runs.
        "opensuse-tumbleweed" => Some("opensuse/tumbleweed:latest".to_string()),
        // Other Ubuntu derivatives name their base release by codename.
        // Everything else is rolling: arch, cachyos, endeavouros, ...
        _ if release_value(os_release, "ID_LIKE").is_some_and(|likes| {
            likes
                .split_whitespace()
                .any(|like| like.eq_ignore_ascii_case("ubuntu"))
        }) =>
        {
            release_value(os_release, "UBUNTU_CODENAME")
                .and_then(|codename| ubuntu_codename_version(&codename))
                .map(|value| format!("ubuntu:{value}"))
        }
        _ => None,
    }
}

#[cfg(test)]
mod target_tests {
    use super::{parse_target, TargetDistro};

    #[test]
    fn explicit_family_keeps_the_hosts_pinned_image() {
        use super::DistroInfo;
        let mut host = DistroInfo::from_os_release("ID=fedora\nVERSION_ID=\"45\"\n");
        host.base_image = "fedora:45".to_string();
        assert_eq!(TargetDistro::Fedora.info(&host).base_image, "fedora:45");
        // Another family still uses its own default.
        assert_eq!(
            TargetDistro::Debian.info(&host).base_image,
            DistroInfo::for_family(super::DistroFamily::Debian).base_image
        );
    }

    #[test]
    fn explicit_family_only_inherits_the_matching_distribution_image() {
        use super::DistroInfo;
        let mut ubuntu = DistroInfo::from_os_release("ID=ubuntu\nVERSION_ID=\"24.04\"\n");
        ubuntu.base_image = "ubuntu:24.04".to_string();
        assert_eq!(
            TargetDistro::Debian.info(&ubuntu).base_image,
            "debian:stable-slim"
        );
        assert_eq!(
            TargetDistro::Ubuntu.info(&ubuntu).base_image,
            "ubuntu:24.04"
        );

        // Ubuntu-family derivatives inherit the Ubuntu image.
        for id in ["pop", "linuxmint", "lmde"] {
            let mut derivative = ubuntu.clone();
            derivative.id = id.to_string();
            assert_eq!(
                TargetDistro::Ubuntu.info(&derivative).base_image,
                "ubuntu:24.04"
            );
        }

        // A RHEL derivative keeps its own image for --target=fedora.
        let mut alma = DistroInfo::from_os_release("ID=almalinux\nVERSION_ID=\"9.5\"\n");
        alma.base_image = "almalinux:9".to_string();
        assert_eq!(TargetDistro::Fedora.info(&alma).base_image, "fedora:latest");
    }

    #[test]
    fn old_releases_are_outside_the_matrix() {
        for image in [
            "debian:11",
            "debian:12",
            "ubuntu:22.04",
            "fedora:43",
            "opensuse/leap:15.6",
        ] {
            assert!(super::outside_support_matrix(image), "{image}");
        }
        for image in [
            "debian:13",
            "ubuntu:24.04",
            "ubuntu:26.10",
            "fedora:44",
            "fedora:45",
            "opensuse/leap:16.1",
            "opensuse/tumbleweed",
            "archlinux:latest",
            "custom:1.0",
            "",
        ] {
            assert!(!super::outside_support_matrix(image), "{image}");
        }
    }

    #[test]
    fn the_presets_name_the_derivatives_and_their_images() {
        for (image, label) in super::target_presets() {
            assert_eq!(super::target_image_label(image), *label);
            let parsed = parse_target(image).expect(image);
            assert_eq!(parsed.1.as_deref(), Some(*image), "{image}");
        }
        // An image outside the list keeps its own tag as label.
        assert_eq!(super::target_image_label("debian:sid"), "debian:sid");
        // Every derivative family resolves to the matching engine family.
        for (image, family) in [
            ("debian:13", TargetDistro::Debian),
            ("ubuntu:24.04", TargetDistro::Ubuntu),
            ("almalinux:9", TargetDistro::Fedora),
            ("rocky:9", TargetDistro::Fedora),
            ("opensuse/leap:16.1", TargetDistro::Suse),
            ("opensuse/tumbleweed", TargetDistro::Suse),
            ("archlinux:latest", TargetDistro::Arch),
        ] {
            assert_eq!(parse_target(image).map(|(distro, _)| distro), Some(family));
        }
    }

    #[test]
    fn free_image_tags_are_accepted_without_a_tag() {
        assert_eq!(
            parse_target("debian:sid"),
            Some((TargetDistro::Debian, Some("debian:sid".to_string())))
        );
        assert_eq!(
            parse_target("opensuse/tumbleweed"),
            Some((TargetDistro::Suse, Some("opensuse/tumbleweed".to_string())))
        );
        assert_eq!(
            parse_target("opensuse/slowroll").map(|(distro, _)| distro),
            Some(TargetDistro::Suse)
        );
        for image in [
            "almalinux:9",
            "oraclelinux:9",
            "rockylinux:9",
            "quay.io/centos/centos:stream9",
            "registry.access.redhat.com/ubi9/ubi",
        ] {
            assert!(parse_target(image).is_some(), "{image}");
        }
        // Nonsense still does not fall back to the host silently.
        assert!(parse_target("not-a-target").is_none());
        assert!(parse_target("unknown/image").is_none());
    }

    #[test]
    fn target_with_release_is_detected() {
        let (distro, image) = parse_target("ubuntu:24.04").expect("valid");
        assert_eq!(distro, TargetDistro::Ubuntu);
        assert_eq!(image.as_deref(), Some("ubuntu:24.04"));

        let (distro, image) = parse_target("debian:13").expect("valid");
        assert_eq!(distro, TargetDistro::Debian);
        assert_eq!(image.as_deref(), Some("debian:13"));

        let (distro, image) = parse_target("fedora:45").expect("valid");
        assert_eq!(distro, TargetDistro::Fedora);
        assert_eq!(image.as_deref(), Some("fedora:45"));

        let (distro, image) = parse_target("opensuse/leap:16.1").expect("valid");
        assert_eq!(distro, TargetDistro::Suse);
        assert_eq!(image.as_deref(), Some("opensuse/leap:16.1"));
    }

    #[test]
    fn target_without_tag_stays_family_choice() {
        let (distro, image) = parse_target("debian").expect("valid");
        assert_eq!(distro, TargetDistro::Debian);
        assert_eq!(image, None);

        let (distro, image) = parse_target("ubuntu").expect("valid");
        assert_eq!(distro, TargetDistro::Ubuntu);
        assert_eq!(image, None);

        let (distro, image) = parse_target("auto").expect("valid");
        assert_eq!(distro, TargetDistro::Auto);
        assert_eq!(image, None);
    }

    #[test]
    fn invalid_targets_are_rejected() {
        assert!(parse_target("unbekannt:1").is_none());
        assert!(parse_target("debian:1 3").is_none());
        assert!(parse_target("debian:").is_none());
        assert!(parse_target("../evil:1").is_none());
    }
}

#[cfg(test)]
mod image_tests {
    use super::pinned_image;

    #[test]
    fn derivative_hosts_map_to_their_own_release_image() {
        assert_eq!(
            pinned_image("ID=pop\nVERSION_ID=\"24.04\"\n", None).as_deref(),
            Some("ubuntu:24.04")
        );
        assert_eq!(
            pinned_image("ID=pop\nUBUNTU_CODENAME=noble\n", None).as_deref(),
            Some("ubuntu:24.04")
        );
        for (os_release, expected) in [
            ("ID=almalinux\nVERSION_ID=\"9.5\"\n", "almalinux:9"),
            ("ID=rocky\nVERSION_ID=\"9.4\"\n", "rockylinux:9"),
            (
                "ID=rhel\nVERSION_ID=\"9.4\"\n",
                "registry.access.redhat.com/ubi9/ubi",
            ),
            (
                "ID=centos\nVERSION_ID=\"9\"\n",
                "quay.io/centos/centos:stream9",
            ),
            ("ID=oraclelinux\nVERSION_ID=\"9.5\"\n", "oraclelinux:9"),
        ] {
            assert_eq!(pinned_image(os_release, None).as_deref(), Some(expected));
        }
    }

    #[test]
    fn other_ubuntu_derivatives_pin_the_codename_release() {
        use super::{DistroInfo, TargetDistro};
        let os_release =
            "ID=example\nID_LIKE=\"ubuntu debian\"\nVERSION_ID=\"17\"\nUBUNTU_CODENAME=noble\n";
        assert_eq!(
            pinned_image(os_release, None).as_deref(),
            Some("ubuntu:24.04")
        );
        let mut host = DistroInfo::from_os_release(os_release);
        host.base_image = "ubuntu:24.04".to_string();
        assert_eq!(TargetDistro::Ubuntu.info(&host).base_image, "ubuntu:24.04");
    }

    #[test]
    fn image_follows_host_version() {
        let debian = "ID=debian\nVERSION_ID=\"13\"\n";
        assert_eq!(pinned_image(debian, None).as_deref(), Some("debian:13"));

        let ubuntu = "ID=ubuntu\nVERSION_ID=\"26.10\"\n";
        assert_eq!(pinned_image(ubuntu, None).as_deref(), Some("ubuntu:26.10"));

        // Mint has no image of its own: the Ubuntu base counts.
        let mint = "ID=linuxmint\nVERSION_ID=\"22.3\"\n";
        assert_eq!(
            pinned_image(mint, Some("24.04")).as_deref(),
            Some("ubuntu:24.04")
        );
        // Without an upstream entry the standard image stays.
        assert_eq!(pinned_image(mint, None), None);

        let fedora = "ID=fedora\nVERSION_ID=45\n";
        assert_eq!(pinned_image(fedora, None).as_deref(), Some("fedora:45"));

        let leap = "ID=\"opensuse-leap\"\nVERSION_ID=\"16.1\"\n";
        assert_eq!(
            pinned_image(leap, None).as_deref(),
            Some("opensuse/leap:16.1")
        );

        // Tumbleweed is rolling but has its own image; the family default
        // would be Leap.
        let tumbleweed =
            "ID=\"opensuse-tumbleweed\"\nNAME=\"openSUSE Tumbleweed\"\nVERSION_ID=\"20251201\"\n";
        assert_eq!(
            pinned_image(tumbleweed, None).as_deref(),
            Some("opensuse/tumbleweed:latest")
        );

        // Rolling release stays on latest.
        let arch = "ID=arch\n";
        assert_eq!(pinned_image(arch, None), None);
        let cachy = "ID=cachyos\nID_LIKE=arch\n";
        assert_eq!(pinned_image(cachy, None), None);
        assert_eq!(pinned_image("", None), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arch_and_cachyos_are_detected() {
        let info = DistroInfo::from_os_release("ID=cachyos\nID_LIKE=\"arch\"\nNAME=\"CachyOS\"\n");
        assert_eq!(info.family, DistroFamily::Arch);
        assert_eq!(info.base_image, "archlinux:latest");
        assert_eq!(info.search_command, "pacman -Fq");
    }

    #[test]
    fn debian_and_ubuntu_are_detected() {
        let info = DistroInfo::from_os_release("ID=ubuntu\nID_LIKE=debian\nNAME=\"Ubuntu\"\n");
        assert_eq!(info.family, DistroFamily::Debian);
        assert_eq!(info.base_image, "ubuntu:latest");
        assert_eq!(info.search_command, "apt-file search");
    }

    #[test]
    fn target_keys_are_parsed() {
        assert_eq!(TargetDistro::from_key("auto"), TargetDistro::Auto);
        assert_eq!(TargetDistro::from_key("arch"), TargetDistro::Arch);
        assert_eq!(TargetDistro::from_key("ubuntu"), TargetDistro::Ubuntu);
        assert_eq!(TargetDistro::from_key("mint"), TargetDistro::Ubuntu);
        assert_eq!(TargetDistro::from_key("linuxmint"), TargetDistro::Ubuntu);
        assert_eq!(TargetDistro::from_key("rhel"), TargetDistro::Fedora);
        assert_eq!(TargetDistro::from_key("opensuse"), TargetDistro::Suse);
    }

    #[test]
    fn target_distro_chooses_matching_image() {
        let host = DistroInfo::for_family(DistroFamily::Arch);
        assert_eq!(TargetDistro::Auto.info(&host).family, DistroFamily::Arch);
        assert_eq!(
            TargetDistro::Arch.info(&host).base_image,
            "archlinux:latest"
        );
        assert_eq!(
            TargetDistro::Debian.info(&host).base_image,
            "debian:stable-slim"
        );
        assert_eq!(TargetDistro::Ubuntu.info(&host).base_image, "ubuntu:latest");
        assert_eq!(TargetDistro::Fedora.info(&host).base_image, "fedora:latest");
        assert_eq!(
            TargetDistro::Suse.info(&host).base_image,
            "opensuse/leap:latest"
        );
    }

    #[test]
    fn debian_uses_debian_image() {
        let info = DistroInfo::from_os_release("ID=debian\nID_LIKE=debian\nNAME=\"Debian\"\n");
        assert_eq!(info.base_image, "debian:stable-slim");
    }

    #[test]
    fn ubuntu_uses_ubuntu_image() {
        let info = DistroInfo::from_os_release("ID=ubuntu\nID_LIKE=debian\nNAME=\"Ubuntu\"\n");
        assert_eq!(info.base_image, "ubuntu:latest");
    }

    #[test]
    fn fedora_is_detected() {
        let info = DistroInfo::from_os_release("ID=fedora\nNAME=\"Fedora Linux\"\n");
        assert_eq!(info.family, DistroFamily::Fedora);
        assert_eq!(info.search_command, "dnf provides");
    }

    #[test]
    fn opensuse_is_detected() {
        let info = DistroInfo::from_os_release(
            "ID=opensuse-leap\nID_LIKE=\"suse opensuse\"\nNAME=\"openSUSE Leap\"\n",
        );
        assert_eq!(info.family, DistroFamily::Suse);
        assert_eq!(info.base_image, "opensuse/leap:latest");
        assert_eq!(info.package_manager, "zypper");
    }

    #[test]
    fn unknown_distro_is_not_mapped_to_a_foreign_family() {
        let info = DistroInfo::from_os_release("ID=gensomething\nNAME=\"Gen\"\n");
        assert_eq!(info.family, DistroFamily::Unknown);
        // No image and no package manager: the build aborts with a diagnosis
        // instead of running in a container of another distribution.
        assert!(info.base_image.is_empty());
        assert!(info.package_manager.is_empty());
        assert!(info.search_command.is_empty());
        assert_eq!(info.label(), "Gen");
    }

    #[test]
    fn a_host_without_os_release_still_has_a_label() {
        let info = DistroInfo::from_os_release("");
        assert_eq!(info.family, DistroFamily::Unknown);
        assert_eq!(info.label(), "unknown");
    }
    #[test]
    fn unknown_target_is_not_the_host() {
        use super::*;
        // A tagless image names its distribution instead of becoming the host.
        assert_eq!(
            parse_target("opensuse/tumbleweed"),
            Some((TargetDistro::Suse, Some("opensuse/tumbleweed".to_string())))
        );
        assert_eq!(parse_target("example.invalid/whatever"), None);
        // Gueltige Formen bleiben.
        assert_eq!(parse_target("auto"), Some((TargetDistro::Auto, None)));
        assert_eq!(parse_target("opensuse"), Some((TargetDistro::Suse, None)));
        assert_eq!(
            parse_target("opensuse/tumbleweed:latest"),
            Some((
                TargetDistro::Suse,
                Some("opensuse/tumbleweed:latest".to_string())
            ))
        );
    }
}
