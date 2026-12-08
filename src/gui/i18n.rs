//! Zentrale Internationalisierung (EN/DE/TR/ES/FR) und Theme-Verwaltung.
//!
//! Alle Texte – GUI wie Build-Orchestrierung – liegen in dieser Datei.
//! Die Systemsprache wird beim Start aus `LC_ALL`, `LC_MESSAGES` und `LANG`
//! ermittelt; `de*` → Deutsch, `tr*` → Türkisch, `es*` → Spanisch,
//! `fr*` → Französisch, alles andere → Englisch.

use serde::{Deserialize, Serialize};
use std::env;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    En,
    De,
    Tr,
    Es,
    Fr,
}

impl Language {
    /// Erkennt die Systemsprache aus den üblichen Locale-Variablen.
    pub fn detect() -> Self {
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(value) = env::var(key) {
                let value = value.trim().to_lowercase();
                if value.is_empty() || value == "c" || value == "posix" {
                    continue;
                }
                if value.starts_with("de") {
                    return Language::De;
                }
                if value.starts_with("tr") {
                    return Language::Tr;
                }
                if value.starts_with("es") {
                    return Language::Es;
                }
                if value.starts_with("fr") {
                    return Language::Fr;
                }
            }
        }
        Language::En
    }

    /// Alle unterstützten Sprachen in der Reihenfolge des Dropdowns.
    pub const ALL: [Language; 5] = [
        Language::En,
        Language::De,
        Language::Tr,
        Language::Es,
        Language::Fr,
    ];

    #[allow(dead_code)]
    pub fn code(self) -> &'static str {
        match self {
            Language::En => "en",
            Language::De => "de",
            Language::Tr => "tr",
            Language::Es => "es",
            Language::Fr => "fr",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Language::En => "EN",
            Language::De => "DE",
            Language::Tr => "TR",
            Language::Es => "ES",
            Language::Fr => "FR",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    Auto,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn next(self) -> Self {
        match self {
            ThemeMode::Auto => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
            ThemeMode::Dark => ThemeMode::Auto,
        }
    }

    /// `Auto` fragt das System; ein nicht ermittelbares Theme gilt als hell.
    pub fn is_dark(self) -> bool {
        match self {
            ThemeMode::Auto => dark_light::detect() == dark_light::Mode::Dark,
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
        }
    }
}

pub struct Texts {
    pub lang: Language,
}

impl Texts {
    pub fn new(lang: Language) -> Self {
        Self { lang }
    }

    /// Reihenfolge: EN, DE, TR, ES, FR.
    pub fn get(
        &self,
        en: &'static str,
        de: &'static str,
        tr: &'static str,
        es: &'static str,
        fr: &'static str,
    ) -> &'static str {
        match self.lang {
            Language::En => en,
            Language::De => de,
            Language::Tr => tr,
            Language::Es => es,
            Language::Fr => fr,
        }
    }

    // ---------- GUI ----------

    pub fn subtitle(&self) -> &'static str {
        self.get(
            "Isolated package builds from Git repositories",
            "Isolierte Paket-Builds aus Git-Repositories",
            "Git depolarından izole paket derlemeleri",
            "Compilación aislada de paquetes desde repositorios Git",
            "Compilation isolée de paquets depuis des dépôts Git",
        )
    }
    pub fn repo_url(&self) -> &'static str {
        self.get(
            "Repository URL",
            "Repository-URL",
            "Depo bağlantısı",
            "URL del repositorio",
            "URL du dépôt",
        )
    }
    pub fn clear_url(&self) -> &'static str {
        self.get(
            "Clear URL",
            "URL löschen",
            "URL'yi temizle",
            "Borrar URL",
            "Effacer l'URL",
        )
    }
    pub fn repo_hint(&self) -> &'static str {
        self.get(
            "Git URL of the repository",
            "Git-URL des Repositories",
            "Depo Git URL'si",
            "URL Git del repositorio",
            "URL Git du dépôt",
        )
    }
    pub fn build_start(&self) -> &'static str {
        self.get(
            "Start build",
            "Build starten",
            "Derlemeyi başlat",
            "Iniciar compilación",
            "Lancer la compilation",
        )
    }
    pub fn build_options_title(&self) -> &'static str {
        self.get(
            "Build options",
            "Build-Optionen",
            "Derleme seçenekleri",
            "Opciones de compilación",
            "Options de compilation",
        )
    }
    pub fn build_options_refresh(&self) -> &'static str {
        self.get(
            "Refresh",
            "Aktualisieren",
            "Yenile",
            "Actualizar",
            "Actualiser",
        )
    }
    pub fn build_options_project(&self) -> &'static str {
        self.get("Project:", "Projekt:", "Proje:", "Proyecto:", "Projet :")
    }
    pub fn build_options_loading(&self) -> &'static str {
        self.get(
            "Reading Cargo, CMake and Meson options...",
            "Cargo-, CMake- und Meson-Optionen werden gelesen...",
            "Cargo, CMake ve Meson seçenekleri okunuyor...",
            "Leyendo opciones de Cargo, CMake y Meson...",
            "Lecture des options Cargo, CMake et Meson...",
        )
    }
    pub fn build_options_none(&self) -> &'static str {
        self.get(
            "This project declares no selectable build options.",
            "Dieses Projekt deklariert keine auswählbaren Build-Optionen.",
            "Bu proje seçilebilir derleme seçeneği bildirmiyor.",
            "Este proyecto no declara opciones de compilación seleccionables.",
            "Ce projet ne déclare aucune option de compilation sélectionnable.",
        )
    }
    pub fn build_options_extra(&self) -> &'static str {
        self.get(
            "Additional CMake/Meson options (KEY=VALUE):",
            "Zusätzliche CMake-/Meson-Optionen (KEY=VALUE):",
            "Ek CMake/Meson seçenekleri (KEY=VALUE):",
            "Opciones adicionales de CMake/Meson (KEY=VALUE):",
            "Options CMake/Meson supplémentaires (KEY=VALUE) :",
        )
    }
    pub fn build_options_advanced(&self) -> &'static str {
        self.get(
            "Set additional options manually",
            "Zusätzliche Optionen manuell setzen",
            "Ek seçenekleri elle ayarla",
            "Establecer opciones adicionales manualmente",
            "Définir des options supplémentaires manuellement",
        )
    }
    pub fn build_options_skip_frontend(&self) -> &'static str {
        self.get(
            "Skip the Python frontend (Python only)",
            "Python-Frontend überspringen (nur Python)",
            "Python ön yüzünü atla (yalnızca Python)",
            "Omitir el frontend de Python (solo Python)",
            "Ignorer le frontend Python (Python uniquement)",
        )
    }
    pub fn build_options_note(&self) -> &'static str {
        self.get(
            "Only values that differ from the project default are passed. The target image is never changed and no repository is mixed in.",
            "Nur vom Projektstandard abweichende Werte werden übergeben. Das Ziel-Image wird nie geändert und kein Repository eingebunden.",
            "Yalnızca proje varsayılanından farklı değerler aktarılır. Hedef imaj asla değiştirilmez ve ek depo eklenmez.",
            "Solo se pasan los valores que difieren del valor predeterminado del proyecto. La imagen de destino nunca se cambia y no se mezcla ningún repositorio.",
            "Seules les valeurs différentes de la valeur par défaut du projet sont transmises. L'image cible n'est jamais modifiée et aucun dépôt n'est ajouté.",
        )
    }
    pub fn build_options_detection_failed(&self) -> &'static str {
        self.get(
            "Option detection failed: {}",
            "Optionserkennung fehlgeschlagen: {}",
            "Seçenek algılama başarısız: {}",
            "Error al detectar las opciones: {}",
            "Échec de la détection des options : {}",
        )
    }
    pub fn build_options_detection_fallback(&self) -> &'static str {
        self.get(
            "The build can still start with the project defaults.",
            "Die Kompilierung kann trotzdem mit den Projektstandards starten.",
            "Derleme yine de proje varsayılanlarıyla başlayabilir.",
            "La compilación aún puede iniciarse con los valores predeterminados del proyecto.",
            "La compilation peut tout de même démarrer avec les valeurs par défaut du projet.",
        )
    }
    pub fn build_options_cargo_group(&self) -> &'static str {
        self.get(
            "Cargo features",
            "Cargo-Features",
            "Cargo özellikleri",
            "Características de Cargo",
            "Fonctionnalités Cargo",
        )
    }
    pub fn build_options_cmake_group(&self) -> &'static str {
        self.get(
            "CMake options",
            "CMake-Optionen",
            "CMake seçenekleri",
            "Opciones de CMake",
            "Options CMake",
        )
    }
    pub fn build_options_meson_group(&self) -> &'static str {
        self.get(
            "Meson options",
            "Meson-Optionen",
            "Meson seçenekleri",
            "Opciones de Meson",
            "Options Meson",
        )
    }
    pub fn check_requirements(&self) -> &'static str {
        self.get(
            "Check requirements",
            "Anforderungen prüfen",
            "Gereksinimleri denetle",
            "Comprobar requisitos",
            "Vérifier les prérequis",
        )
    }
    pub fn build_cancelled_hint(&self) -> &'static str {
        self.get(
            "Build cancelled.",
            "Build abgebrochen.",
            "Derleme iptal edildi.",
            "Compilación cancelada.",
            "Compilation annulée.",
        )
    }
    pub fn engine_missing_title(&self) -> &'static str {
        self.get(
            "No container engine found",
            "Keine Container-Engine gefunden",
            "Konteyner motoru bulunamadı",
            "No se encontró ningún motor de contenedores",
            "Aucun moteur de conteneurs trouvé",
        )
    }
    pub fn engine_missing_text(&self) -> &'static str {
        self.get(
            "Podman or Docker is required to run builds. Please install one of them and restart git2pkg.",
            "Für Builds wird Podman oder Docker benötigt. Bitte installiere eine der beiden Engines und starte git2pkg neu.",
            "Derleme yapmak için Podman veya Docker gerekir. Lütfen ikisinden birini kurun ve git2pkg'yi yeniden başlatın.",
            "Se necesita Podman o Docker para compilar. Instala uno de ellos y vuelve a iniciar git2pkg.",
            "Podman ou Docker est nécessaire pour compiler. Installez l'un des deux puis redémarrez git2pkg.",
        )
    }
    pub fn engine_selected_missing_title(&self, engine: &str) -> String {
        self.get(
            "{} is not installed",
            "{} ist nicht installiert",
            "{} kurulu değil",
            "{} no está instalado",
            "{} n'est pas installé",
        )
        .replace("{}", engine)
    }
    pub fn engine_selected_missing_text(&self, engine: &str) -> String {
        self.get(
            "Select another engine or install {} and restart git2pkg.",
            "Wähle eine andere Engine oder installiere {} und starte git2pkg neu.",
            "Başka bir motor seçin veya {} kurup git2pkg'yi yeniden başlatın.",
            "Selecciona otro motor o instala {} y reinicia git2pkg.",
            "Choisissez un autre moteur ou installez {} puis redémarrez git2pkg.",
        )
        .replace("{}", engine)
    }
    pub fn engine_universe_hint(&self) -> &'static str {
        self.get(
            "If the package is missing: sudo add-apt-repository universe",
            "Falls das Paket fehlt: sudo add-apt-repository universe",
            "Paket bulunamazsa: sudo add-apt-repository universe",
            "Si falta el paquete: sudo add-apt-repository universe",
            "Si le paquet manque : sudo add-apt-repository universe",
        )
    }
    pub fn copy(&self) -> &'static str {
        self.get("Copy", "Kopieren", "Kopyala", "Copiar", "Copier")
    }
    pub fn target_release(&self) -> &'static str {
        self.get(
            "Target release",
            "Ziel-Release",
            "Hedef sürüm",
            "Versión objetivo",
            "Version cible",
        )
    }

    pub fn release_presets(&self) -> &'static str {
        self.get(
            "Presets",
            "Vorlagen",
            "Hazır ayarlar",
            "Ajustes",
            "Préréglages",
        )
    }

    pub fn target_release_invalid(&self, value: &str) -> String {
        self.get(
            "Unknown release image '{}' - use an image tag such as debian:13 or opensuse/tumbleweed.",
            "Unbekanntes Release-Image '{}' - nutze einen Image-Tag wie debian:13 oder opensuse/tumbleweed.",
            "Bilinmeyen sürüm imajı '{}' - debian:13 veya opensuse/tumbleweed gibi bir imaj etiketi kullan.",
            "Imagen de versión desconocida '{}': usa una etiqueta como debian:13 u opensuse/tumbleweed.",
            "Image de version inconnue '{}' : utilisez une étiquette comme debian:13 ou opensuse/tumbleweed.",
        )
        .replace("{}", value)
    }

    pub fn target_outside_matrix(&self) -> &'static str {
        self.get(
            "Target {} is outside the tested support matrix (Debian 13, Ubuntu 24.04/26.04/26.10, Fedora 44/45, openSUSE Tumbleweed/Leap 16.x). The build may fail on its older toolchain.",
            "Ziel {} liegt außerhalb der getesteten Support-Matrix (Debian 13, Ubuntu 24.04/26.04/26.10, Fedora 44/45, openSUSE Tumbleweed/Leap 16.x). Der Build kann an der älteren Toolchain scheitern.",
            "Hedef {} test edilen destek matrisinin dışında (Debian 13, Ubuntu 24.04/26.04/26.10, Fedora 44/45, openSUSE Tumbleweed/Leap 16.x). Derleme eski araç zinciri nedeniyle başarısız olabilir.",
            "El destino {} está fuera de la matriz de soporte probada (Debian 13, Ubuntu 24.04/26.04/26.10, Fedora 44/45, openSUSE Tumbleweed/Leap 16.x). La compilación puede fallar por su cadena de herramientas antigua.",
            "La cible {} est hors de la matrice de support testée (Debian 13, Ubuntu 24.04/26.04/26.10, Fedora 44/45, openSUSE Tumbleweed/Leap 16.x). La compilation peut échouer à cause de sa chaîne d'outils ancienne.",
        )
    }

    pub fn target_release_auto(&self) -> &'static str {
        self.get(
            "Automatic (host)",
            "Automatisch (Host)",
            "Otomatik (sistem)",
            "Automático (host)",
            "Automatique (hôte)",
        )
    }

    pub fn target_format(&self) -> &'static str {
        self.get(
            "Target format:",
            "Zielformat:",
            "Hedef biçim:",
            "Formato de destino:",
            "Format cible :",
        )
    }

    /// Anzeige des automatisch gewählten nativen Paketziels.
    #[allow(dead_code)]
    pub fn native_package_badge(&self, extension: &str, distro: &str) -> String {
        match self.lang {
            Language::En => format!("Native system package ({extension} \u{2014} {distro})"),
            Language::De => format!("Natives Systempaket ({extension} \u{2014} {distro})"),
            Language::Tr => format!("Yerel sistem paketi ({extension} \u{2014} {distro})"),
            Language::Es => format!("Paquete del sistema nativo ({extension} \u{2014} {distro})"),
            Language::Fr => format!("Paquet système natif ({extension} \u{2014} {distro})"),
        }
    }

    pub fn target_auto(&self, extension: &str, distro: &str) -> String {
        match self.lang {
            Language::En => {
                format!("Auto \u{2014} native system package ({extension} \u{2014} {distro})")
            }
            Language::De => {
                format!("Auto \u{2014} Natives Systempaket ({extension} \u{2014} {distro})")
            }
            Language::Tr => {
                format!("Otomatik \u{2014} yerel sistem paketi ({extension} \u{2014} {distro})")
            }
            Language::Es => {
                format!("Auto \u{2014} paquete del sistema nativo ({extension} \u{2014} {distro})")
            }
            Language::Fr => {
                format!("Auto \u{2014} paquet système natif ({extension} \u{2014} {distro})")
            }
        }
    }

    /// Auto entry for a host whose distribution is not supported. The build
    /// aborts for such a host, so no package format may be promised.
    pub fn target_auto_unsupported(&self, distro: &str) -> String {
        self.get(
            "Auto — unsupported host ({distro}); choose a target",
            "Auto — nicht unterstützter Host ({distro}); Ziel wählen",
            "Otomatik — desteklenmeyen sistem ({distro}); hedef seçin",
            "Auto — equipo no compatible ({distro}); elige un objetivo",
            "Auto — hôte non pris en charge ({distro}) ; choisissez une cible",
        )
        .replace("{distro}", distro)
    }

    pub fn target_arch(&self) -> &'static str {
        self.get(
            "Arch Linux / CachyOS (.pkg.tar.zst)",
            "Arch Linux / CachyOS (.pkg.tar.zst)",
            "Arch Linux / CachyOS (.pkg.tar.zst)",
            "Arch Linux / CachyOS (.pkg.tar.zst)",
            "Arch Linux / CachyOS (.pkg.tar.zst)",
        )
    }

    pub fn target_debian(&self) -> &'static str {
        self.get(
            "Debian / Ubuntu / Linux Mint (.deb)",
            "Debian / Ubuntu / Linux Mint (.deb)",
            "Debian / Ubuntu / Linux Mint (.deb)",
            "Debian / Ubuntu / Linux Mint (.deb)",
            "Debian / Ubuntu / Linux Mint (.deb)",
        )
    }

    pub fn target_fedora(&self) -> &'static str {
        self.get(
            "Fedora / RHEL (.rpm)",
            "Fedora / RHEL (.rpm)",
            "Fedora / RHEL (.rpm)",
            "Fedora / RHEL (.rpm)",
            "Fedora / RHEL (.rpm)",
        )
    }

    pub fn target_suse(&self) -> &'static str {
        self.get(
            "openSUSE (.rpm)",
            "openSUSE (.rpm)",
            "openSUSE (.rpm)",
            "openSUSE (.rpm)",
            "openSUSE (.rpm)",
        )
    }

    /// Dauerhafter Hinweis in der Eingabemaske, wenn das Ziel eine fremde
    /// Distribution ist. Erscheint vor dem Bau, nicht erst danach.
    pub fn cross_build_notice(&self, distro: &str) -> String {
        match self.lang {
            Language::En => format!(
                "Cross build: this creates a package for {distro}. It cannot be installed on this system."
            ),
            Language::De => format!(
                "Cross-Build: Es entsteht ein Paket für {distro}. Auf diesem System lässt es sich nicht installieren."
            ),
            Language::Tr => format!(
                "Çapraz derleme: {distro} için paket oluşturulur. Bu sistemde kurulamaz."
            ),
            Language::Es => format!(
                "Compilación cruzada: se crea un paquete para {distro}. No se puede instalar en este sistema."
            ),
            Language::Fr => format!(
                "Compilation croisée : le paquet est destiné à {distro}. Il ne peut pas être installé sur ce système."
            ),
        }
    }

    pub fn cross_build_hint(&self, distro: &str) -> String {
        match self.lang {
            Language::En => format!("The package for {distro} is ready in the output folder. It cannot be installed on this system."),
            Language::De => format!("Das Paket für {distro} liegt im Ausgabeordner bereit. Es kann auf diesem System nicht installiert werden."),
            Language::Tr => format!("{distro} için paket çıktı klasöründe hazır. Bu sistemde kurulamaz."),
            Language::Es => format!("El paquete para {distro} está listo en la carpeta de salida. No se puede instalar en este sistema."),
            Language::Fr => format!("Le paquet pour {distro} est prêt dans le dossier de sortie. Il ne peut pas être installé sur ce système."),
        }
    }

    pub fn open_output_folder(&self) -> &'static str {
        self.get(
            "Open output folder",
            "Ausgabeordner öffnen",
            "Çıktı klasörünü aç",
            "Abrir carpeta de salida",
            "Ouvrir le dossier de sortie",
        )
    }

    pub fn close_only(&self) -> &'static str {
        self.get("Close", "Schließen", "Kapat", "Cerrar", "Fermer")
    }

    pub fn strategy_default(&self) -> &'static str {
        self.get("Standard", "Standard", "Standart", "Estándar", "Standard")
    }

    pub fn strategy_system_libs(&self) -> &'static str {
        self.get(
            "System libraries without deps/ prebuild",
            "System-Bibliotheken ohne deps/-Vorbau",
            "Sistem kitaplıkları, deps/ ön derlemesi yok",
            "Bibliotecas del sistema sin preconstrucción de deps/",
            "Bibliothèques système sans pré-compilation de deps/",
        )
    }

    pub fn strategy_repo_script(&self) -> &'static str {
        self.get(
            "Repository build script",
            "Repository-Buildskript",
            "Depo derleme betiği",
            "Script de compilación del repositorio",
            "Script de compilation du dépôt",
        )
    }

    pub fn strategy_direct(&self) -> &'static str {
        self.get(
            "Direct build-system fallback",
            "Direkter Build-System-Fallback",
            "Doğrudan derleme sistemi yedeği",
            "Respaldo directo del sistema de compilación",
            "Repli direct du système de compilation",
        )
    }

    /// Lokalisierter Anzeigename einer Build-Strategie für die GUI.
    pub fn strategy_label(&self, strategy: crate::core::container::BuildStrategy) -> &'static str {
        match strategy {
            crate::core::container::BuildStrategy::Default => self.strategy_default(),
            crate::core::container::BuildStrategy::SystemLibsOnly => self.strategy_system_libs(),
            crate::core::container::BuildStrategy::RepoScript => self.strategy_repo_script(),
            crate::core::container::BuildStrategy::DirectStagingFallback => self.strategy_direct(),
        }
    }

    pub fn next_strategy(&self, label: &str) -> String {
        match self.lang {
            Language::En => format!("Next strategy: {label}"),
            Language::De => format!("Nächste Strategie: {label}"),
            Language::Tr => format!("Sonraki strateji: {label}"),
            Language::Es => format!("Siguiente estrategia: {label}"),
            Language::Fr => format!("Prochaine stratégie : {label}"),
        }
    }
    pub fn output_folder(&self) -> &'static str {
        self.get(
            "Output folder:",
            "Ausgabeordner:",
            "Çıktı klasörü:",
            "Carpeta de salida:",
            "Dossier de sortie :",
        )
    }
    pub fn browse(&self) -> &'static str {
        self.get(
            "Browse...",
            "Ändern...",
            "Değiştir...",
            "Examinar...",
            "Parcourir...",
        )
    }
    pub fn output_dir_error(&self) -> &'static str {
        self.get(
            "Could not create output folder: {}",
            "Ausgabeordner konnte nicht erstellt werden: {}",
            "Çıktı klasörü oluşturulamadı: {}",
            "No se pudo crear la carpeta de salida: {}",
            "Impossible de créer le dossier de sortie : {}",
        )
    }
    pub fn error_empty_url(&self) -> &'static str {
        self.get(
            "Please enter a Git URL.",
            "Bitte eine Git-URL eingeben.",
            "Lütfen bir Git URL'si girin.",
            "Introduzca una URL de Git.",
            "Veuillez saisir une URL Git.",
        )
    }
    pub fn error_bad_scheme(&self) -> &'static str {
        self.get(
            "The URL must start with http:// or https://.",
            "Die URL muss mit http:// oder https:// beginnen.",
            "URL, http:// veya https:// ile başlamalıdır.",
            "La URL debe empezar por http:// o https://.",
            "L'URL doit commencer par http:// ou https://.",
        )
    }
    pub fn live_log(&self) -> &'static str {
        self.get(
            "Live log",
            "Live-Log",
            "Canlı günlük",
            "Registro en vivo",
            "Journal en direct",
        )
    }

    pub fn cancelling_build(&self) -> &'static str {
        self.get(
            "Stopping build…",
            "Build wird abgebrochen…",
            "Derleme durduruluyor…",
            "Deteniendo compilación…",
            "Arrêt de la compilation…",
        )
    }

    pub fn cancel_build(&self) -> &'static str {
        self.get(
            "Cancel build",
            "Build abbrechen",
            "Derlemeyi iptal et",
            "Cancelar compilación",
            "Annuler la compilation",
        )
    }

    pub fn ok_understood(&self) -> &'static str {
        self.get(
            "OK, got it",
            "OK, verstanden",
            "Tamam, anladım",
            "Entendido",
            "OK, compris",
        )
    }

    pub fn cross_build_warning(&self) -> &'static str {
        self.get(
            "Note: Cross-builds for another distribution may work, but cannot be guaranteed for all projects. If something fails, please test building directly on the target distribution.",
            "Hinweis: Cross-Builds für eine andere Distribution können funktionieren, lassen sich aber nicht für alle Projekte garantieren. Falls es hakt, teste den Bau bitte direkt auf der jeweiligen Ziel-Distribution.",
            "Not: Başka bir dağıtım için çapraz derleme çalışabilir ancak tüm projeler için garanti edilemez. Bir sorun olursa lütfen hedef dağıtımda doğrudan derlemeyi deneyin.",
            "Nota: Las compilaciones cruzadas para otra distribución pueden funcionar, pero no se pueden garantizar para todos los proyectos. Si algo falla, prueba a compilar directamente en la distribución de destino.",
            "Remarque : les compilations croisées pour une autre distribution peuvent fonctionner, mais ne sont pas garanties pour tous les projets. En cas de problème, veuillez tester la compilation directement sur la distribution cible.",
        )
    }

    pub fn build_running(&self) -> &'static str {
        self.get(
            "Build running in container \u{2026}",
            "Build läuft im Container \u{2026}",
            "Derleme konteynerda çalışıyor \u{2026}",
            "Compilación en ejecución en el contenedor \u{2026}",
            "Compilation en cours dans le conteneur \u{2026}",
        )
    }
    pub fn copy_log(&self) -> &'static str {
        self.get(
            "Copy log",
            "Log kopieren",
            "Günlüğü kopyala",
            "Copiar registro",
            "Copier le journal",
        )
    }
    pub fn save_log(&self) -> &'static str {
        self.get(
            "Save log",
            "Log speichern",
            "Günlüğü kaydet",
            "Guardar registro",
            "Enregistrer le journal",
        )
    }
    pub fn log_jump_to_end(&self) -> &'static str {
        self.get(
            "Jump to end",
            "Zum Ende",
            "Sona git",
            "Ir al final",
            "Aller à la fin",
        )
    }
    pub fn log_saved(&self) -> &'static str {
        self.get(
            "Log saved: {}",
            "Log gespeichert: {}",
            "Günlük kaydedildi: {}",
            "Registro guardado: {}",
            "Journal enregistré : {}",
        )
    }
    pub fn log_autosaved(&self) -> &'static str {
        self.get(
            "Previous build log saved: {}",
            "Vorheriges Build-Log gespeichert: {}",
            "Önceki derleme günlüğü kaydedildi: {}",
            "Registro de compilación anterior guardado: {}",
            "Journal de compilation précédent enregistré : {}",
        )
    }
    pub fn log_save_failed(&self) -> &'static str {
        self.get(
            "Could not save log: {}",
            "Log konnte nicht gespeichert werden: {}",
            "Günlük kaydedilemedi: {}",
            "No se pudo guardar el registro: {}",
            "Impossible d’enregistrer le journal : {}",
        )
    }
    pub fn context_copy(&self) -> &'static str {
        self.get("Copy", "Kopieren", "Kopyala", "Copiar", "Copier")
    }
    pub fn context_select_all(&self) -> &'static str {
        self.get(
            "Select all",
            "Alles auswählen",
            "Tümünü seç",
            "Seleccionar todo",
            "Tout sélectionner",
        )
    }
    pub fn context_paste(&self) -> &'static str {
        self.get("Paste", "Einfügen", "Yapıştır", "Pegar", "Coller")
    }
    pub fn context_cut(&self) -> &'static str {
        self.get("Cut", "Ausschneiden", "Kes", "Cortar", "Couper")
    }
    #[allow(dead_code)]
    pub fn retry_alternative(&self) -> &'static str {
        self.get(
            "Retry (Different Strategy)",
            "Erneut versuchen (Andere Strategie)",
            "Yeniden dene (Farklı strateji)",
            "Reintentar (Otra estrategia)",
            "Réessayer (Autre stratégie)",
        )
    }
    pub fn ready(&self) -> &'static str {
        self.get("Ready", "Bereit", "Hazır", "Listo", "Prêt")
    }
    pub fn starting(&self) -> &'static str {
        self.get(
            "Starting …",
            "Startet …",
            "Başlatılıyor …",
            "Iniciando …",
            "Démarrage …",
        )
    }
    pub fn success_step(&self) -> &'static str {
        self.get(
            "Completed successfully",
            "Erfolgreich abgeschlossen",
            "Başarıyla tamamlandı",
            "Completado correctamente",
            "Terminé avec succès",
        )
    }
    pub fn failed_step(&self) -> &'static str {
        self.get("Failed", "Fehlgeschlagen", "Başarısız", "Fallido", "Échec")
    }
    pub fn cancelled_step(&self) -> &'static str {
        self.get(
            "Cancelled",
            "Abgebrochen",
            "İptal edildi",
            "Cancelado",
            "Annulé",
        )
    }
    pub fn thread_error(&self) -> &'static str {
        self.get(
            "The build thread ended unexpectedly.",
            "Build-Thread wurde unerwartet beendet.",
            "Derleme iş parçacığı beklenmedik şekilde sonlandı.",
            "El hilo de compilación terminó inesperadamente.",
            "Le thread de compilation s'est terminé de manière inattendue.",
        )
    }
    pub fn result(&self) -> &'static str {
        self.get("Result", "Ergebnis", "Sonuç", "Resultado", "Résultat")
    }
    pub fn open_dir(&self) -> &'static str {
        self.get(
            "Open output folder (./dist/)",
            "Zielordner öffnen (./dist/)",
            "Çıktı klasörünü aç (./dist/)",
            "Abrir carpeta de salida (./dist/)",
            "Ouvrir le dossier de sortie (./dist/)",
        )
    }
    pub fn save_recipe(&self) -> &'static str {
        self.get(
            "Save build recipe",
            "Build-Rezept speichern",
            "Derleme tarifini kaydet",
            "Guardar receta de compilación",
            "Enregistrer la recette de compilation",
        )
    }
    pub fn install_package(&self) -> &'static str {
        self.get(
            "Install package",
            "Paket installieren",
            "Paketi kur",
            "Instalar paquete",
            "Installer le paquet",
        )
    }
    pub fn recipe_hint(&self) -> &'static str {
        self.get(
            "Recipe copied to clipboard (build script stays in the cache).",
            "Rezept in Zwischenablage kopiert (Build-Skript bleibt im Cache).",
            "Tarif panoya kopyalandı (derleme betiği önbellekte kalır).",
            "Receta copiada al portapapeles (el script sigue en la caché).",
            "Recette copiée dans le presse-papiers (le script reste dans le cache).",
        )
    }
    pub fn confirm_heading(&self) -> &'static str {
        self.get(
            "The following command will be executed:",
            "Folgender Befehl wird ausgeführt:",
            "Şu komut çalıştırılacak:",
            "Se ejecutará el siguiente comando:",
            "La commande suivante sera exécutée :",
        )
    }
    pub fn confirm_run(&self) -> &'static str {
        self.get(
            "Confirm and run",
            "Bestätigen und ausführen",
            "Onayla ve çalıştır",
            "Confirmar y ejecutar",
            "Confirmer et exécuter",
        )
    }
    pub fn cancel(&self) -> &'static str {
        self.get("Cancel", "Abbrechen", "İptal", "Cancelar", "Annuler")
    }
    pub fn open_folder_error(&self) -> &'static str {
        self.get(
            "Could not open folder: {}",
            "Ordner konnte nicht geöffnet werden: {}",
            "Klasör açılamadı: {}",
            "No se pudo abrir la carpeta: {}",
            "Impossible d'ouvrir le dossier : {}",
        )
    }
    pub fn status_host(&self) -> &'static str {
        self.get("Host:", "Host:", "Sunucu:", "Equipo:", "Hôte :")
    }
    pub fn status_id(&self) -> &'static str {
        self.get("ID:", "ID:", "Kimlik:", "ID:", "Identifiant :")
    }
    pub fn status_target(&self) -> &'static str {
        self.get("Target", "Ziel", "Hedef", "Destino", "Cible")
    }

    pub fn status_image(&self) -> &'static str {
        self.get(
            "Base image:",
            "Basis-Image:",
            "Temel görüntü:",
            "Imagen base:",
            "Image de base :",
        )
    }
    pub fn status_search(&self) -> &'static str {
        self.get("Search:", "Suche:", "Arama:", "Búsqueda:", "Recherche :")
    }
    pub fn status_engine(&self) -> &'static str {
        self.get("Engine:", "Engine:", "Motor:", "Motor:", "Moteur :")
    }
    pub fn status_step(&self) -> &'static str {
        self.get("Step:", "Schritt:", "Adım:", "Paso:", "Étape :")
    }
    pub fn status_language(&self) -> &'static str {
        self.get("Language:", "Sprache:", "Dil:", "Idioma:", "Langue :")
    }
    pub fn status_theme(&self) -> &'static str {
        self.get("Theme:", "Design:", "Tema:", "Tema:", "Thème :")
    }
    pub fn theme_auto(&self) -> &'static str {
        self.get("Auto", "Auto", "Otomatik", "Automático", "Auto")
    }
    pub fn theme_light(&self) -> &'static str {
        self.get("Light", "Hell", "Açık", "Claro", "Clair")
    }
    pub fn theme_dark(&self) -> &'static str {
        self.get("Dark", "Dunkel", "Koyu", "Oscuro", "Sombre")
    }
    pub fn theme_label(&self, mode: ThemeMode) -> &'static str {
        match mode {
            ThemeMode::Auto => self.theme_auto(),
            ThemeMode::Light => self.theme_light(),
            ThemeMode::Dark => self.theme_dark(),
        }
    }

    // ---------- Über / Info ----------

    pub fn info_button(&self) -> &'static str {
        self.get("Info", "Info", "Bilgi", "Info", "Info")
    }
    pub fn info_title(&self) -> &'static str {
        self.get(
            "About git2pkg",
            "Über git2pkg",
            "git2pkg hakkında",
            "Acerca de git2pkg",
            "À propos de git2pkg",
        )
    }
    pub fn about_description(&self) -> &'static str {
        self.get(
            "Builds Linux programs from a Git repository in a temporary container. Your own system is not changed.",
            "Baut Linux-Programme aus einem Git-Repository in einem temporären Container. Dein eigenes System wird nicht verändert.",
            "Bir Git deposundan Linux programlarını geçici bir konteynerde derler. Kendi sisteminiz değişmez.",
            "Compila programas de Linux desde un repositorio Git en un contenedor temporal. Tu sistema no se modifica.",
            "Compile des programmes Linux depuis un dépôt Git dans un conteneur temporaire. Votre système n’est pas modifié.",
        )
    }
    pub fn link_repository(&self) -> &'static str {
        self.get(
            "Source code / Repository",
            "Quellcode / Repository",
            "Kaynak kod / Depo",
            "Código fuente / Repositorio",
            "Code source / Dépôt",
        )
    }
    pub fn link_support(&self) -> &'static str {
        self.get(
            "♥ Support the project",
            "♥ Projekt unterstützen",
            "♥ Projeyi destekle",
            "♥ Apoyar el proyecto",
            "♥ Soutenir le projet",
        )
    }
    pub fn close(&self) -> &'static str {
        self.get("Close", "Schließen", "Kapat", "Cerrar", "Fermer")
    }

    // ---------- Build-Orchestrierung ----------

    pub fn step_workdir(&self) -> &'static str {
        self.get(
            "Creating working directory",
            "Arbeitsverzeichnis anlegen",
            "Çalışma dizini oluşturuluyor",
            "Creando directorio de trabajo",
            "Création du répertoire de travail",
        )
    }
    pub fn step_clone(&self) -> &'static str {
        self.get(
            "Cloning repository",
            "Repository klonen",
            "Depo klonlanıyor",
            "Clonando repositorio",
            "Clonage du dépôt",
        )
    }
    pub fn step_build_system(&self, name: &str) -> String {
        format!(
            "{}: {}",
            self.get(
                "Build system",
                "Build-System",
                "Derleme sistemi",
                "Sistema de compilación",
                "Système de compilation",
            ),
            name
        )
    }
    pub fn step_strategy_round(
        &self,
        strategy: &str,
        index: u8,
        total: u8,
        round: u8,
        max_rounds: u8,
    ) -> String {
        format!(
            "{} {}/{}: {} — {} {}/{}",
            self.get(
                "Strategy",
                "Strategie",
                "Strateji",
                "Estrategia",
                "Stratégie"
            ),
            index,
            total,
            strategy,
            self.get("Round", "Runde", "Tur", "Ronda", "Tour"),
            round,
            max_rounds
        )
    }

    #[allow(dead_code)]
    pub fn step_attempt(&self, current: u8, max: u8) -> String {
        format!(
            "{} {}/{}",
            self.get(
                "Build attempt",
                "Build-Versuch",
                "Derleme denemesi",
                "Intento de compilación",
                "Tentative de compilation",
            ),
            current,
            max
        )
    }
    pub fn step_search(&self, label: &str) -> String {
        format!(
            "{} {}",
            self.get(
                "Searching package for",
                "Suche Paket für",
                "Paket aranıyor:",
                "Buscando paquete para",
                "Recherche du paquet pour",
            ),
            label
        )
    }
    pub fn step_install(&self, package: &str) -> String {
        format!(
            "{}: {}",
            self.get(
                "Installing in container",
                "Nachinstallation im Container",
                "Kapsayıcıya kuruluyor",
                "Instalando en el contenedor",
                "Installation dans le conteneur",
            ),
            package
        )
    }
    pub fn step_copy_artifacts(&self) -> &'static str {
        self.get(
            "Copying artifacts to ./dist",
            "Artefakte nach ./dist kopieren",
            "Yapıtlar ./dist içine kopyalanıyor",
            "Copiando artefactos a ./dist",
            "Copie des artefacts vers ./dist",
        )
    }
    pub fn err_clone_failed(&self) -> &'static str {
        self.get(
            "git clone failed – check the URL.",
            "git clone ist fehlgeschlagen – URL prüfen.",
            "git clone başarısız – URL'yi kontrol edin.",
            "Error en git clone: compruebe la URL.",
            "Échec de git clone – vérifiez l'URL.",
        )
    }
    pub fn err_failure_class(&self, class: &str) -> String {
        let head = self.get(
            "Build failed. Diagnosis: ",
            "Build fehlgeschlagen. Diagnose: ",
            "Derleme başarısız. Tanı: ",
            "Compilación fallida. Diagnóstico: ",
            "Compilation échouée. Diagnostic : ",
        );
        format!("{}{}", head, class)
    }
    pub fn err_unsupported_arch(&self, arch: &str) -> String {
        let template = self.get(
            "git2pkg only builds 64-bit packages (x86_64, aarch64); this host reports '{}'. 32-bit targets are not supported.",
            "git2pkg baut nur 64-Bit-Pakete (x86_64, aarch64); dieser Host meldet '{}'. 32-Bit-Ziele werden nicht unterstützt.",
            "git2pkg yalnızca 64 bit paketler üretir (x86_64, aarch64); bu sistem '{}' bildiriyor. 32 bit hedefler desteklenmez.",
            "git2pkg solo genera paquetes de 64 bits (x86_64, aarch64); este equipo informa '{}'. Los objetivos de 32 bits no son compatibles.",
            "git2pkg ne produit que des paquets 64 bits (x86_64, aarch64) ; cet hôte indique « {} ». Les cibles 32 bits ne sont pas prises en charge.",
        );
        template.replace("{}", arch)
    }

    pub fn err_unsupported_distro(&self, name: &str) -> String {
        let template = self.get(
            "git2pkg does not support this host distribution ('{}'). Pass an explicit target, for example --target=debian:13 or --target=ubuntu:24.04.",
            "git2pkg unterstützt diese Host-Distribution ('{}') nicht. Gib ein Ziel explizit an, zum Beispiel --target=debian:13 oder --target=ubuntu:24.04.",
            "git2pkg bu ana makine dağıtımını ('{}') desteklemiyor. Hedefi açıkça belirtin, örneğin --target=debian:13 veya --target=ubuntu:24.04.",
            "git2pkg no admite esta distribución del equipo ('{}'). Indica un objetivo explícito, por ejemplo --target=debian:13 o --target=ubuntu:24.04.",
            "git2pkg ne prend pas en charge cette distribution hôte (« {} »). Indiquez une cible explicite, par exemple --target=debian:13 ou --target=ubuntu:24.04.",
        );
        template.replace("{}", name)
    }

    pub fn err_module_rejected(&self, module: &str) -> String {
        let template = self.get(
            "The CMake module '{}' is installed, but the project's own finder rejects it. That is usually a version or component requirement, not a missing package.",
            "Das CMake-Modul '{}' ist installiert, aber das projekt-eigene Find-Modul lehnt es ab. Meist ist das eine Versions- oder Komponenten-Anforderung, kein fehlendes Paket.",
            "CMake modülü '{}' kurulu, ancak projenin kendi find modülü onu reddediyor. Bu genellikle bir sürüm veya bileşen gereksinimidir, eksik paket değildir.",
            "El módulo CMake '{}' está instalado, pero el módulo de búsqueda del proyecto lo rechaza. Normalmente es un requisito de versión o de componentes, no un paquete que falte.",
            "Le module CMake « {} » est installé, mais le module de recherche du projet le refuse. Il s'agit généralement d'une exigence de version ou de composants, pas d'un paquet manquant.",
        );
        template.replace("{}", module)
    }

    pub fn err_no_package(&self, label: &str) -> String {
        format!(
            "{} {}",
            self.get(
                "No package found for",
                "Kein Paket gefunden für",
                "Paket bulunamadı:",
                "No se encontró paquete para",
                "Aucun paquet trouvé pour",
            ),
            label
        )
    }
    pub fn err_max_attempts(&self, max: u8, output: &str) -> String {
        let head = match self.lang {
            Language::En => format!("Build failed after {} attempts.", max),
            Language::De => format!("Build nach {} Versuchen fehlgeschlagen.", max),
            Language::Tr => format!("Derleme {} denemeden sonra başarısız oldu.", max),
            Language::Es => format!("Compilación fallida tras {} intentos.", max),
            Language::Fr => format!("Compilation échouée après {} tentatives.", max),
        };
        format!("{}\n{}", head, output)
    }
    pub fn log_setup(&self, manager: &str) -> String {
        format!(
            "== git2pkg: {} ({}) ==",
            self.get(
                "Setup",
                "Setup",
                "Kurulum",
                "Configuración",
                "Configuration"
            ),
            manager
        )
    }
    pub fn log_extra(&self, packages: &str) -> String {
        format!(
            "== git2pkg: {} {} ==",
            self.get(
                "Extra packages",
                "Nachinstallation",
                "Ek paketler",
                "Paquetes adicionales",
                "Paquets supplémentaires",
            ),
            packages
        )
    }
    pub fn log_binary_build(&self) -> &'static str {
        self.get(
            "== git2pkg: binary build ==",
            "== git2pkg: Binary-Build ==",
            "== git2pkg: İkili derleme ==",
            "== git2pkg: compilación binaria ==",
            "== git2pkg: compilation binaire ==",
        )
    }
    #[allow(dead_code)]
    pub fn log_pkgbuild(&self) -> &'static str {
        "== git2pkg: PKGBUILD/makepkg =="
    }
    #[allow(dead_code)]
    pub fn log_deb(&self) -> &'static str {
        "== git2pkg: dpkg-deb =="
    }
    #[allow(dead_code)]
    pub fn log_rpm(&self) -> &'static str {
        "== git2pkg: rpmbuild =="
    }
    pub fn unknown_system(&self) -> &'static str {
        self.get(
            "No known build system detected – trying a generic build.",
            "Kein bekanntes Build-System erkannt – generischer Versuch.",
            "Bilinen derleme sistemi yok – genel derleme deneniyor.",
            "No se detectó un sistema de compilación conocido – se intenta una compilación genérica.",
            "Aucun système de compilation connu détecté – tentative de compilation générique.",
        )
    }
    pub fn err_no_artifacts(&self) -> &'static str {
        self.get(
            "Build reported success but produced no artifacts.",
            "Build meldete Erfolg, aber es wurden keine Artefakte erzeugt.",
            "Derleme başarılı bildirdi ancak yapıt üretmedi.",
            "La compilación terminó correctamente pero no produjo artefactos.",
            "La compilation a réussi mais n'a produit aucun artefacte.",
        )
    }
    pub fn cli_header(&self, engine: &str, distro: &str) -> String {
        format!("git2pkg CLI – {} – {}", engine, distro)
    }
    pub fn cli_done(&self) -> &'static str {
        self.get(
            "==> Build successful. Artifacts in ./dist/:",
            "==> Build erfolgreich. Artefakte in ./dist/:",
            "==> Derleme başarılı. Yapıtlar ./dist/ içinde:",
            "==> Compilación correcta. Artefactos en ./dist/:",
            "==> Compilation réussie. Artefacts dans ./dist/ :",
        )
    }
    pub fn cli_install(&self, command: &str) -> String {
        format!(
            "{} {}",
            self.get(
                "Install:",
                "Installieren:",
                "Kurulum:",
                "Instalar:",
                "Installer :"
            ),
            command
        )
    }
    pub fn cli_failed(&self, error: &str) -> String {
        format!(
            "{} {}",
            self.get(
                "==> Error:",
                "==> Fehler:",
                "==> Hata:",
                "==> Error:",
                "==> Erreur :"
            ),
            error
        )
    }

    pub fn install_success_title(&self) -> &'static str {
        self.get(
            "Package built successfully",
            "Paket erfolgreich gebaut",
            "Paket başarıyla derlendi",
            "Paquete compilado correctamente",
            "Paquet compilé avec succès",
        )
    }
    pub fn install_success_body(&self) -> &'static str {
        self.get(
            "Built package:",
            "Fertiges Paket:",
            "Derlenen paket:",
            "Paquete compilado:",
            "Paquet compilé :",
        )
    }
    pub fn install_question(&self) -> &'static str {
        self.get(
            "Do you want to install this package on your system now?",
            "Möchtest du dieses Paket jetzt auf deinem System installieren?",
            "Bu paketi şimdi sistemine kurmak istiyor musun?",
            "¿Quieres instalar este paquete en tu sistema ahora?",
            "Voulez-vous installer ce paquet sur votre système maintenant ?",
        )
    }
    pub fn install_now(&self) -> &'static str {
        self.get(
            "Install now",
            "Jetzt installieren",
            "Şimdi kur",
            "Instalar ahora",
            "Installer maintenant",
        )
    }
    pub fn install_later(&self) -> &'static str {
        self.get(
            "Later / Close",
            "Später / Schließen",
            "Sonra / Kapat",
            "Más tarde / Cerrar",
            "Plus tard / Fermer",
        )
    }
    pub fn install_running(&self) -> &'static str {
        self.get(
            "Starting installation …",
            "Installation wird gestartet …",
            "Kurulum başlatılıyor …",
            "Iniciando instalación …",
            "Lancement de l’installation …",
        )
    }
    pub fn install_ok(&self) -> &'static str {
        self.get(
            "Installation successful.",
            "Installation erfolgreich.",
            "Kurulum başarılı.",
            "Instalación correcta.",
            "Installation réussie.",
        )
    }
    /// Shown when a failed install names a download or mirror problem, even
    /// after the index was refreshed.
    pub fn install_mirror_error(&self) -> &'static str {
        self.get(
            "The package index could not be fetched completely - a mirror may be stale or unreachable. Refresh the mirror list and try again.",
            "Der Paketindex konnte nicht vollständig geladen werden - ein Mirror ist eventuell veraltet oder nicht erreichbar. Mirror-Liste aktualisieren und erneut versuchen.",
            "Paket dizini tamamen alınamadı - bir yansı güncel olmayabilir veya erişilemiyor. Yansı listesini yenileyip tekrar deneyin.",
            "No se pudo obtener el índice de paquetes por completo: un espejo puede estar desactualizado o inaccesible. Actualiza la lista de espejos e inténtalo de nuevo.",
            "L'index des paquets n'a pas pu être récupéré complètement : un miroir est peut-être obsolète ou inaccessible. Actualisez la liste des miroirs et réessayez.",
        )
    }

    pub fn install_conflict_hint(&self, owner: &str, remove: &str) -> String {
        self.get(
            "Installation blocked: the package conflicts with `{owner}`. Remove the old package first: `{remove}`.",
            "Installation blockiert: Das Paket steht in Konflikt mit `{owner}`. Entferne zuerst das alte Paket: `{remove}`.",
            "Kurulum engellendi: paket `{owner}` ile çakışıyor. Önce eski paketi kaldır: `{remove}`.",
            "Instalación bloqueada: el paquete entra en conflicto con `{owner}`. Elimina primero el paquete antiguo: `{remove}`.",
            "Installation bloquée : le paquet est en conflit avec `{owner}`. Supprimez d'abord l'ancien paquet : `{remove}`.",
        )
        .replace("{owner}", owner)
        .replace("{remove}", remove)
    }

    pub fn install_failed(&self) -> &'static str {
        self.get(
            "Installation failed:",
            "Installation fehlgeschlagen:",
            "Kurulum başarısız:",
            "Error en la instalación:",
            "Échec de l’installation :",
        )
    }
    pub fn cleanup_title(&self) -> &'static str {
        self.get(
            "Clean up build cache?",
            "Build-Cache aufräumen?",
            "Derleme önbelleğini temizle?",
            "¿Limpiar la caché de compilación?",
            "Nettoyer le cache de compilation ?",
        )
    }
    pub fn cleanup_body(&self) -> &'static str {
        self.get(
            "The last build did not finish. You can delete the build cache (the Git repository cache is kept) or everything in the cache before git2pkg exits.",
            "Der letzte Build wurde nicht abgeschlossen. Du kannst den Build-Cache löschen (der Git-Repository-Cache bleibt erhalten) oder alles im Cache, bevor git2pkg beendet wird.",
            "Son derleme tamamlanmadı. git2pkg kapanmadan önce derleme önbelleğini (Git deposu önbelleği korunur) veya önbellekteki her şeyi silebilirsin.",
            "La última compilación no terminó. Puedes eliminar la caché de compilación (la caché del repositorio Git se conserva) o todo en la caché antes de que se cierre git2pkg.",
            "La dernière compilation ne s'est pas terminée. Vous pouvez supprimer le cache de compilation (le cache du dépôt Git est conservé) ou tout le cache avant la fermeture de git2pkg.",
        )
    }

    pub fn retry_failed_title(&self) -> &'static str {
        self.get(
            "Build failed",
            "Build fehlgeschlagen",
            "Derleme başarısız",
            "Compilación fallida",
            "Compilation échouée",
        )
    }
    pub fn retry_failed_question(&self) -> &'static str {
        self.get(
            "Do you want to retry using the cached source and an alternative build strategy?",
            "Möchtest du den Build mit dem vorhandenen Quellcode-Cache und einer alternativen Strategie erneut versuchen?",
            "Mevcut kaynak kodu önbelleği ve alternatif bir stratejiyle derlemeyi yeniden denemek istiyor musun?",
            "¿Quieres reintentar usando la caché de código fuente y una estrategia alternativa?",
            "Voulez-vous réessayer avec le cache des sources et une autre stratégie ?",
        )
    }
    /// Shown when every applicable strategy has already failed for this
    /// repository and target; the retry offer disappears with it.
    pub fn reset_rules(&self) -> &'static str {
        self.get(
            "Reset…",
            "Zurücksetzen…",
            "Sıfırla…",
            "Restablecer…",
            "Réinitialiser…",
        )
    }

    pub fn reset_title(&self) -> &'static str {
        self.get(
            "Reset learned rules",
            "Gelernte Regeln zurücksetzen",
            "Öğrenilen kuralları sıfırla",
            "Restablecer reglas aprendidas",
            "Réinitialiser les règles apprises",
        )
    }

    pub fn reset_body(&self) -> &'static str {
        self.get(
            "Delete all self-learned rules and recipes? The repository cache is kept.",
            "Alle selbst gelernten Regeln und Rezepte wirklich löschen? Der Repository-Cache bleibt erhalten.",
            "Kendi öğrendiği tüm kurallar ve tarifler silinsin mi? Depo önbelleği korunur.",
            "¿Eliminar todas las reglas y recetas aprendidas? La caché del repositorio se conserva.",
            "Supprimer toutes les règles et recettes apprises ? Le cache des dépôts est conservé.",
        )
    }

    pub fn reset_confirm(&self) -> &'static str {
        self.get(
            "Reset",
            "Zurücksetzen",
            "Sıfırla",
            "Restablecer",
            "Réinitialiser",
        )
    }

    pub fn rules_reset(&self) -> &'static str {
        self.get(
            "Learned rules deleted.",
            "Gelernte Regeln gelöscht.",
            "Öğrenilen kurallar silindi.",
            "Reglas aprendidas eliminadas.",
            "Règles apprises supprimées.",
        )
    }

    pub fn rules_reset_empty(&self) -> &'static str {
        self.get(
            "There were no learned rules to delete.",
            "Es waren keine gelernten Regeln vorhanden.",
            "Silinecek öğrenilmiş kural yoktu.",
            "No había reglas aprendidas que eliminar.",
            "Il n'y avait aucune règle apprise à supprimer.",
        )
    }

    pub fn rules_reset_failed(&self, error: &str) -> String {
        self.get(
            "Could not delete the learned rules: {}",
            "Die gelernten Regeln konnten nicht gelöscht werden: {}",
            "Öğrenilen kurallar silinemedi: {}",
            "No se pudieron eliminar las reglas aprendidas: {}",
            "Impossible de supprimer les règles apprises : {}",
        )
        .replace("{}", error)
    }

    pub fn export_rules(&self) -> &'static str {
        self.get(
            "Export rules…",
            "Regeln exportieren…",
            "Kuralları dışa aktar…",
            "Exportar reglas…",
            "Exporter les règles…",
        )
    }

    pub fn import_rules(&self) -> &'static str {
        self.get(
            "Import rules…",
            "Regeln importieren…",
            "Kuralları içe aktar…",
            "Importar reglas…",
            "Importer les règles…",
        )
    }

    pub fn rules_exported(&self, path: &str) -> String {
        self.get(
            "Rules exported to {}",
            "Regeln exportiert nach {}",
            "Kurallar şuraya aktarıldı: {}",
            "Reglas exportadas a {}",
            "Règles exportées vers {}",
        )
        .replace("{}", path)
    }

    pub fn rules_imported(&self, imported: usize, existing: usize, rejected: usize) -> String {
        self.get(
            "Rules imported: {} new, {} already present, {} rejected",
            "Regeln importiert: {} neu, {} bereits vorhanden, {} abgelehnt",
            "Kurallar içe aktarıldı: {} yeni, {} zaten var, {} reddedildi",
            "Reglas importadas: {} nuevas, {} ya presentes, {} rechazadas",
            "Règles importées : {} nouvelles, {} déjà présentes, {} rejetées",
        )
        .replace("{}", &imported.to_string())
        .replacen("{}", &existing.to_string(), 1)
        .replacen("{}", &rejected.to_string(), 1)
    }

    pub fn rules_file_error(&self, error: &str) -> String {
        self.get(
            "Rule file error: {}",
            "Fehler in der Regeldatei: {}",
            "Kural dosyası hatası: {}",
            "Error en el archivo de reglas: {}",
            "Erreur du fichier de règles : {}",
        )
        .replace("{}", error)
    }

    pub fn retry_exhausted(&self) -> &'static str {
        self.get(
            "Every build strategy has already failed for this repository and target. Change the repository or the target, or close this dialog.",
            "Für dieses Repository und Ziel sind bereits alle Build-Strategien fehlgeschlagen. Ändere das Repository oder das Ziel oder schließe diesen Dialog.",
            "Bu depo ve hedef için tüm derleme stratejileri zaten başarısız oldu. Depoyu veya hedefi değiştirin ya da bu pencereyi kapatın.",
            "Todas las estrategias de compilación ya han fallado para este repositorio y objetivo. Cambia el repositorio o el objetivo, o cierra este diálogo.",
            "Toutes les stratégies de compilation ont déjà échoué pour ce dépôt et cette cible. Changez le dépôt ou la cible, ou fermez cette fenêtre.",
        )
    }
    pub fn retry_failed_yes(&self) -> &'static str {
        self.get(
            "Yes, try another strategy",
            "Ja, mit anderer Strategie versuchen",
            "Evet, farklı bir stratejiyle dene",
            "Sí, probar con otra estrategia",
            "Oui, essayer une autre stratégie",
        )
    }
    pub fn retry_failed_cancel(&self) -> &'static str {
        self.get(
            "Cancel / Check log",
            "Abbrechen / Log prüfen",
            "İptal / Günlüğü kontrol et",
            "Cancelar / Revisar registro",
            "Annuler / Voir le journal",
        )
    }

    pub fn rules_menu(&self) -> &'static str {
        self.get("Tools", "Extras", "Araçlar", "Herramientas", "Outils")
    }

    pub fn learned_rules(&self) -> &'static str {
        self.get(
            "Learned rules:",
            "Gelernte Regeln:",
            "Öğrenilen kurallar:",
            "Reglas aprendidas:",
            "Règles apprises :",
        )
    }

    pub fn clean_version_label(&self) -> &'static str {
        self.get(
            "Package version without Git hash",
            "Paketversion ohne Git-Hash",
            "Git hash olmadan paket sürümü",
            "Versión del paquete sin hash de Git",
            "Version du paquet sans hash Git",
        )
    }

    pub fn clean_version_hint(&self) -> &'static str {
        self.get(
            "Drops the .g<hash> snapshot suffix and a trailing devel marker: 2.1.5devel.gccf6f06 becomes 2.1.5.",
            "Entfernt den .g<hash>-Snapshot-Zusatz und einen abschließenden devel-Marker: aus 2.1.5devel.gccf6f06 wird 2.1.5.",
            ".g<hash> anlık görüntü ekini ve sondaki devel işaretini kaldırır: 2.1.5devel.gccf6f06 -> 2.1.5.",
            "Elimina el sufijo de instantánea .g<hash> y un marcador devel final: 2.1.5devel.gccf6f06 pasa a 2.1.5.",
            "Supprime le suffixe d'instantané .g<hash> et un marqueur devel final : 2.1.5devel.gccf6f06 devient 2.1.5.",
        )
    }

    pub fn require_signature_label(&self) -> &'static str {
        self.get(
            "Require a signed tag or commit",
            "Signierten Tag oder Commit verlangen",
            "İmzalı etiket veya commit iste",
            "Exigir una etiqueta o confirmación firmada",
            "Exiger une étiquette ou un commit signé",
        )
    }

    pub fn require_signature_hint(&self) -> &'static str {
        self.get(
            "Refuses the build unless Git can verify a signature with a trusted key. The signer's key must be in your GPG keyring.",
            "Bricht ab, wenn Git keine Signatur mit einem vertrauenswürdigen Schlüssel verifizieren kann. Der Schlüssel des Signierers muss im GPG-Schlüsselbund liegen.",
            "Git güvenilir bir anahtarla imzayı doğrulayamazsa derlemeyi reddeder. İmzalayanın anahtarı GPG anahtarlığınızda olmalıdır.",
            "Rechaza la compilación si Git no puede verificar una firma con una clave de confianza. La clave del firmante debe estar en su llavero GPG.",
            "Refuse la compilation si Git ne peut pas vérifier une signature avec une clé de confiance. La clé du signataire doit être dans votre trousseau GPG.",
        )
    }

    pub fn isolated_source_label(&self) -> &'static str {
        self.get(
            "Build from an isolated source tree (no .git)",
            "Aus isoliertem Quellbaum bauen (ohne .git)",
            "İzole kaynak ağacından derle (.git olmadan)",
            "Compilar desde un árbol de fuentes aislado (sin .git)",
            "Compiler depuis une arborescence isolée (sans .git)",
        )
    }

    pub fn isolated_source_hint(&self) -> &'static str {
        self.get(
            "Extracts the verified commit with git archive, so the build sees no Git metadata or hooks. Projects that call git describe need the normal mode.",
            "Entpackt den verifizierten Commit mit git archive; der Build sieht keine Git-Metadaten oder Hooks. Projekte, die git describe aufrufen, brauchen den normalen Modus.",
            "Doğrulanmış commit'i git archive ile açar; derleme Git üst verisi veya kanca görmez. git describe çağıran projeler normal modu gerektirir.",
            "Extrae la confirmación verificada con git archive; la compilación no ve metadatos ni ganchos de Git. Los proyectos que llaman a git describe necesitan el modo normal.",
            "Extrait le commit vérifié avec git archive ; la compilation ne voit ni métadonnées ni crochets Git. Les projets qui appellent git describe ont besoin du mode normal.",
        )
    }

    pub fn cache_title(&self) -> &'static str {
        self.get(
            "Repository cache",
            "Repo-Cache",
            "Depo önbelleği",
            "Caché del repositorio",
            "Cache du dépôt",
        )
    }

    /// Name and size are inserted by the caller; both placeholders are named,
    /// so a translation may reorder them.
    pub fn cache_body(&self, path: &str, size: &str) -> String {
        self.get(
            "The cloned source code uses {size} at {path}. Keep it for later rebuilds or delete it now?",
            "Der geklonte Quellcode belegt {size} unter {path}. Für spätere Rebuilds behalten oder jetzt löschen?",
            "Klonlanan kaynak kodu {path} altında {size} yer kaplıyor. Sonraki derlemeler için saklansın mı, yoksa şimdi silinsin mi?",
            "El código clonado ocupa {size} en {path}. ¿Conservarlo para futuras compilaciones o eliminarlo ahora?",
            "Le code cloné occupe {size} dans {path}. Le conserver pour de futures compilations ou le supprimer maintenant ?",
        )
        .replace("{path}", path)
        .replace("{size}", size)
    }

    /// Error-dialog button that names the size of the cache to remove.
    pub fn cache_delete_size(&self, size: &str) -> String {
        self.get(
            "Delete repo cache ({size})",
            "Repo-Cache löschen ({size})",
            "Depo önbelleğini sil ({size})",
            "Eliminar caché del repositorio ({size})",
            "Supprimer le cache du dépôt ({size})",
        )
        .replace("{size}", size)
    }

    pub fn cache_keep(&self) -> &'static str {
        self.get(
            "Keep cache",
            "Cache behalten",
            "Önbelleği koru",
            "Conservar caché",
            "Conserver le cache",
        )
    }

    pub fn cache_delete(&self) -> &'static str {
        self.get(
            "Delete repository cache",
            "Repo-Cache löschen",
            "Depo önbelleğini sil",
            "Eliminar caché del repositorio",
            "Supprimer le cache du dépôt",
        )
    }

    /// Safety question before a destructive cache deletion.
    pub fn cache_delete_confirm_title(&self) -> &'static str {
        self.get(
            "Delete cache?",
            "Cache löschen?",
            "Önbellek silinsin mi?",
            "¿Eliminar la caché?",
            "Supprimer le cache ?",
        )
    }

    /// Names what a cache deletion really removes.
    pub fn cache_delete_confirm_body(&self, everything: bool) -> &'static str {
        if everything {
            self.get(
                "This deletes the stored dependencies (deps) and the compiled build objects. The next build must create everything again from scratch.",
                "Dabei werden gespeicherte Abhängigkeiten (deps) und bereits kompilierte Build-Objekte gelöscht. Der nächste Build muss alles komplett neu erstellen.",
                "Bu, saklanan bağımlılıkları (deps) ve derlenmiş derleme nesnelerini siler. Sonraki derleme her şeyi sıfırdan yeniden oluşturmalıdır.",
                "Esto elimina las dependencias almacenadas (deps) y los objetos de compilación ya compilados. La próxima compilación debe crearlo todo de nuevo desde cero.",
                "Cela supprime les dépendances stockées (deps) et les objets de compilation déjà compilés. La prochaine compilation devra tout recréer depuis zéro.",
            )
        } else {
            self.get(
                "This deletes the build cache and the compiled build objects. The next build must compile everything again.",
                "Dabei werden der Build-Cache und die kompilierten Build-Objekte gelöscht. Der nächste Build muss alles neu kompilieren.",
                "Bu, derleme önbelleğini ve derlenmiş derleme nesnelerini siler. Sonraki derleme her şeyi yeniden derlemelidir.",
                "Esto elimina la caché de compilación y los objetos de compilación ya compilados. La próxima compilación debe compilarlo todo de nuevo.",
                "Cela supprime le cache de compilation et les objets de compilation déjà compilés. La prochaine compilation devra tout recompiler.",
            )
        }
    }

    pub fn cache_kept(&self) -> &'static str {
        self.get(
            "Repository cache kept.",
            "Repo-Cache behalten.",
            "Depo önbelleği korundu.",
            "Caché del repositorio conservada.",
            "Cache du dépôt conservé.",
        )
    }

    pub fn cache_removed(&self, size: &str) -> String {
        self.get(
            "Repository cache removed ({size} freed).",
            "Repo-Cache gelöscht ({size} freigegeben).",
            "Depo önbelleği silindi ({size} boşaltıldı).",
            "Caché del repositorio eliminada ({size} liberados).",
            "Cache du dépôt supprimé ({size} libérés).",
        )
        .replace("{size}", size)
    }

    pub fn cache_remove_failed(&self, error: &str) -> String {
        self.get(
            "Could not remove the repository cache: {}",
            "Der Repo-Cache konnte nicht gelöscht werden: {}",
            "Depo önbelleği silinemedi: {}",
            "No se pudo eliminar la caché del repositorio: {}",
            "Impossible de supprimer le cache du dépôt : {}",
        )
        .replace("{}", error)
    }

    pub fn cleanup_delete_all(&self) -> &'static str {
        self.get(
            "Delete everything & exit",
            "Alles löschen & beenden",
            "Her şeyi sil ve çık",
            "Eliminar todo y salir",
            "Tout supprimer et quitter",
        )
    }
    pub fn cleanup_delete_artifacts(&self) -> &'static str {
        self.get(
            "Delete build cache & exit",
            "Build-Cache löschen & beenden",
            "Derleme önbelleğini sil ve çık",
            "Eliminar caché de compilación y salir",
            "Supprimer le cache de compilation et quitter",
        )
    }
    pub fn cleanup_delete_nothing(&self) -> &'static str {
        self.get(
            "Delete nothing & exit",
            "Nichts löschen & beenden",
            "Hiçbir şey silme ve çık",
            "No eliminar nada y salir",
            "Ne rien supprimer et quitter",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abgelehntes_modul_wird_in_allen_sprachen_benannt() {
        let de = Texts::new(Language::De);
        assert!(de.err_module_rejected("libnoise").contains("libnoise"));
        let en = Texts::new(Language::En);
        assert!(en.err_module_rejected("libnoise").contains("libnoise"));
        assert!(en.err_module_rejected("libnoise").contains("finder"));
    }

    #[test]
    fn the_exhausted_retry_message_exists_in_every_language() {
        for language in Language::ALL {
            let text = Texts::new(language).retry_exhausted();
            assert!(
                text.contains("build strategy") || text.len() > 40,
                "{language:?}"
            );
        }
    }

    #[test]
    fn unsupported_host_is_named_in_the_message() {
        let en = Texts::new(Language::En);
        let text = en.err_unsupported_distro("Example Linux");
        assert!(text.contains("Example Linux"), "{text}");
        assert!(text.contains("--target="), "{text}");
    }

    #[test]
    fn alle_sprachen_sind_erreichbar() {
        assert_eq!(Language::ALL.len(), 5);
        assert_eq!(Language::En.label(), "EN");
        assert_eq!(Language::De.label(), "DE");
        assert_eq!(Language::Tr.label(), "TR");
        assert_eq!(Language::Es.label(), "ES");
        assert_eq!(Language::Fr.label(), "FR");
    }

    #[test]
    fn retry_button_ist_in_fuenf_sprachen_vorhanden() {
        let de = Texts::new(Language::De).retry_alternative();
        assert_eq!(de, "Erneut versuchen (Andere Strategie)");
        let mut seen = std::collections::HashSet::new();
        for lang in Language::ALL {
            let text = Texts::new(lang).retry_alternative();
            assert!(!text.is_empty(), "leerer Retry-Text für {:?}", lang);
            assert!(seen.insert(text), "doppelter Retry-Text für {:?}", lang);
        }
    }

    #[test]
    fn thema_wechselt_zyklisch() {
        assert_eq!(ThemeMode::Auto.next(), ThemeMode::Light);
        assert_eq!(ThemeMode::Light.next(), ThemeMode::Dark);
        assert_eq!(ThemeMode::Dark.next(), ThemeMode::Auto);
    }

    #[test]
    fn texte_sind_in_fuenf_sprachen_verschieden() {
        let mut seen = std::collections::HashSet::new();
        for lang in Language::ALL {
            let texts = Texts::new(lang);
            assert!(
                seen.insert(texts.build_start()),
                "doppelter Text für {:?}",
                lang
            );
        }
        assert_eq!(Texts::new(Language::De).build_start(), "Build starten");
        assert_eq!(Texts::new(Language::En).build_start(), "Start build");
        assert_eq!(Texts::new(Language::Tr).build_start(), "Derlemeyi başlat");
        assert_eq!(
            Texts::new(Language::Es).build_start(),
            "Iniciar compilación"
        );
        assert_eq!(
            Texts::new(Language::Fr).build_start(),
            "Lancer la compilation"
        );
    }

    #[test]
    fn cross_build_notice_ist_in_fuenf_sprachen_vorhanden() {
        for lang in [
            Language::En,
            Language::De,
            Language::Tr,
            Language::Es,
            Language::Fr,
        ] {
            let text = Texts::new(lang).cross_build_notice("Debian / Ubuntu / Linux Mint");
            assert!(!text.trim().is_empty());
            assert!(text.contains("Debian"));
        }
    }

    #[test]
    fn cross_build_warning_ist_in_fuenf_sprachen_vorhanden() {
        for lang in Language::ALL {
            let text = Texts::new(lang).cross_build_warning();
            assert!(text.len() > 80, "zu kurz für {:?}: {}", lang, text);
        }
        assert!(Texts::new(Language::De)
            .cross_build_warning()
            .starts_with("Hinweis:"));
        assert!(Texts::new(Language::En)
            .cross_build_warning()
            .starts_with("Note:"));
        assert!(Texts::new(Language::Es)
            .cross_build_warning()
            .starts_with("Nota:"));
        assert_eq!(Texts::new(Language::De).ok_understood(), "OK, verstanden");
        assert_eq!(Texts::new(Language::En).ok_understood(), "OK, got it");
        assert_eq!(Texts::new(Language::Tr).ok_understood(), "Tamam, anladım");
        assert_eq!(Texts::new(Language::Es).ok_understood(), "Entendido");
        assert_eq!(Texts::new(Language::Fr).ok_understood(), "OK, compris");
        assert_eq!(Texts::new(Language::En).clear_url(), "Clear URL");
        assert_eq!(Texts::new(Language::De).clear_url(), "URL löschen");
        assert_eq!(Texts::new(Language::Tr).clear_url(), "URL'yi temizle");
        assert_eq!(Texts::new(Language::Es).clear_url(), "Borrar URL");
        assert_eq!(Texts::new(Language::Fr).clear_url(), "Effacer l'URL");
        assert_eq!(Texts::new(Language::En).save_log(), "Save log");
        assert_eq!(Texts::new(Language::De).save_log(), "Log speichern");
        assert_eq!(Texts::new(Language::Tr).save_log(), "Günlüğü kaydet");
        assert_eq!(Texts::new(Language::Es).save_log(), "Guardar registro");
        assert_eq!(
            Texts::new(Language::Fr).save_log(),
            "Enregistrer le journal"
        );
    }

    #[test]
    fn url_kontextmenue_ist_in_allen_sprachen_vorhanden() {
        let paste = [
            Texts::new(Language::En).context_paste(),
            Texts::new(Language::De).context_paste(),
            Texts::new(Language::Tr).context_paste(),
            Texts::new(Language::Es).context_paste(),
            Texts::new(Language::Fr).context_paste(),
        ];
        assert_eq!(paste, ["Paste", "Einfügen", "Yapıştır", "Pegar", "Coller"]);
        let cut = [
            Texts::new(Language::En).context_cut(),
            Texts::new(Language::De).context_cut(),
            Texts::new(Language::Tr).context_cut(),
            Texts::new(Language::Es).context_cut(),
            Texts::new(Language::Fr).context_cut(),
        ];
        assert_eq!(cut, ["Cut", "Ausschneiden", "Kes", "Cortar", "Couper"]);
    }

    #[test]
    fn tuerkische_sonderzeichen_sind_vorhanden() {
        let tr = Texts::new(Language::Tr);
        let build_system = tr.step_build_system("Cargo (Rust)");
        let combined = [
            tr.subtitle(),
            tr.repo_url(),
            tr.build_start(),
            tr.starting(),
            tr.success_step(),
            tr.cancel(),
            tr.copy_log(),
            tr.confirm_run(),
            tr.confirm_heading(),
            tr.step_workdir(),
            &build_system,
            tr.step_clone(),
            tr.log_binary_build(),
            tr.install_package(),
            tr.open_dir(),
        ]
        .concat();
        // Das grosse Ğ steht in natürlichen türkischen Wörtern kaum am Anfang;
        // seine Glyphenabdeckung wurde im eingebetteten Font geprüft.
        for c in ['İ', 'ı', 'ğ', 'ş', 'Ş', 'ç', 'ö', 'ü'] {
            assert!(combined.contains(c), "fehlendes Zeichen: {}", c);
        }
    }

    #[test]
    fn strategie_und_runde_werden_angezeigt() {
        let text = Texts::new(Language::De).step_strategy_round("System-Bibliotheken", 2, 4, 1, 10);
        assert!(text.contains("Strategie 2/4"), "{}", text);
        assert!(text.contains("System-Bibliotheken"), "{}", text);
        assert!(text.contains("Runde 1/10"), "{}", text);
    }

    #[test]
    fn engine_missing_ist_in_allen_sprachen_vorhanden() {
        for language in Language::ALL {
            let texts = Texts::new(language);
            let title = texts.engine_selected_missing_title("Podman");
            let message = texts.engine_selected_missing_text("Docker");
            assert!(title.contains("Podman"), "{language:?}: {title}");
            assert!(message.contains("Docker"), "{language:?}: {message}");
            assert!(
                texts.engine_universe_hint().contains("add-apt-repository"),
                "{language:?}"
            );
        }
    }

    #[test]
    fn fallback_ist_hell() {
        assert!(!ThemeMode::Light.is_dark());
        assert!(ThemeMode::Dark.is_dark());
    }
}
