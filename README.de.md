<p align="center"><img src="assets/app_icon.png" alt="git2pkg" width="128"></p>

[English](README.md) | [Deutsch](README.de.md) | [Türkçe](README.tr.md) | [Español](README.es.md) | [Français](README.fr.md)

# git2pkg

[![CI](https://github.com/hyalcin70/git2pkg/actions/workflows/ci.yml/badge.svg)](https://github.com/hyalcin70/git2pkg/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/hyalcin70/git2pkg?include_prereleases&label=release)](https://github.com/hyalcin70/git2pkg/releases)

Eine kleine Linux-Desktop-GUI, die **unterstützte native Linux-Projekte** aus
Git-Repositories **in einem temporären Wegwerf-Container (Podman/Docker)** baut
und das Ergebnis in einen sichtbaren Ausgabeordner legt (standardmäßig
`~/Downloads/git2pkg`). Das Host-System braucht weder Compiler-Toolchain noch
Build-Bibliotheken.

`git2pkg` arbeitet vollständig lokal, folgt festen Regeln und jeder Schritt ist nachvollziehbar. **Es enthält
keine KI, kein LLM und keine externen API-Aufrufe.** Build-Entscheidungen
erfolgen durch Dateierkennung, reguläre Ausdrücke über Compiler-Ausgaben und
den Paketmanager im Container.

> [!WARNING]
> **Beta-Status:** `git2pkg` ist in der Beta-Phase: Der unterstützte Umfang steht, im Mittelpunkt steht die Stabilität. Bitte in Wegwerf-Containern testen, Backups behalten und Fehler mit dem vollständigen Build-Log melden.

## Screenshots

<p align="center">
  <img src="assets/screenshots/working-build-dark.png" alt="Laufender Build: Live-Log aus dem Container, erkanntes Build-System und Kompilierung" width="49%">
  <img src="assets/screenshots/finished-package-light.png" alt="Fertiges Paket mit Ausgabepfad und nativem Installationsbefehl" width="49%">
</p>
<p align="center">
  <img src="assets/screenshots/multi-distro-target.png" alt="Auswahl eines anderen Ziel-Release" width="49%">
  <img src="assets/screenshots/info-dialog.png" alt="Der Info-Dialog mit Version, Lizenz und der Anzahl gelernter Regeln" width="49%">
</p>

## Unterstützter Anwendungsbereich

`git2pkg` ist für native Linux-Desktop- und CLI-Projekte gebaut. Es ist **kein
universeller Builder**: Die unterstützten Build-Systeme, Zielformate und
Host-Distributionen stehen unten. Was außerhalb dieser Matrix liegt, kann
funktionieren, gehört aber nicht zum getesteten Supportumfang.

| Bereich | Unterstützt |
|---|---|
| Host | x86_64-Linux mit Podman oder Docker |
| Ziele | Arch/CachyOS `.pkg.tar.zst`, Debian/Ubuntu/Mint `.deb`, Fedora/RHEL und openSUSE `.rpm`, einzelne Binary |
| Getestete Releases | Debian 13, Ubuntu 24.04/26.04/26.10 (Linux Mint 22.x), Fedora 44/45, openSUSE Tumbleweed und Leap 16.x |
| Build-Systeme | CMake, Meson, Autotools, Cargo, Go, Python, Make, qmake |
| Abhängigkeitssuche | Distributionspakete im Ziel-Container, nach der Installation verifiziert |
| Nicht unterstützt | Embedded-/Mikrocontroller-Toolchains, mobile Apps, Web-Apps, IDE-Plugins, Kernelmodule, Cross-Architektur-Builds, proprietäre SDKs, die nicht im Container installierbar sind, garantierte Einhaltung von Distributions-Packaging-Richtlinien |

> **ⓘ Information**
>
> **« Öffentlicher Quellcode allein bedeutet keinen Linux-Support. »**
>
> Aber: git2pkg unterstützt Projekte, die Linux offiziell als Ziel haben.
> Maßgeblich ist die Support-Erklärung des Projekts, nicht die Verfügbarkeit
> des Quellcodes.
>
> <details>
> <summary>Detail: Was ist in der Support-Matrix?</summary>
>
> - ✓ **Offizielle Linux-Target-Projekte** (unterstützt durch git2pkg).
> - ✗ **Reine Windows-/macOS-Projekte** und **reine Community-Ports** liegen
>   außerhalb der Support-Matrix.
>
> </details>

`git2pkg` ist kein Ersatz für Distributions-Packaging, AUR, Flatpak oder ein
Sicherheitsaudit. Es baut, was es zuverlässig bauen kann, meldet den Rest klar,
und das fertige Paket sollte auf der Ziel-Distribution getestet werden.

## Warum ich das gebaut habe

Ich entdecke gerne neue Open-Source-Tools auf GitHub, GitLab und anderen
Plattformen – wollte mein Hauptsystem aber nicht mit Dutzenden Build-Bibliotheken
und Header-Dateien zumüllen und mich auch nicht blind auf Drittanbieter-Repos
wie dem AUR verlassen. Deshalb habe ich `git2pkg` gebaut: Der Build läuft in einem temporären
Wegwerf-Container, das Host-System bleibt zu 100 % sauber, und am Ende entsteht
ein natives Paket (`.pkg.tar.zst`, `.deb`, `.rpm`) oder eine einzelne Binary –
per GUI nutzbar.

## Funktionen

- Git-Repository-URL einfügen, Zielformat wählen, auf **Build starten** klicken.
- **Build-Optionen vor dem Build:** git2pkg liest Cargo-Features und
  CMake-/Meson-Optionen aus den Projektmanifesten und zeigt sie in einem Popup.
  Die Standardwerte bleiben ausgewählt; nur geänderte Werte werden an den Build
  übergeben. Eine Aktion „Aktualisieren“ aktualisiert den zwischengespeicherten
  Clone und behält Auswahlen für Optionen, die weiterhin existieren.
- **Vorabprüfung:** `--preflight` in der CLI oder **Anforderungen prüfen** in
  der GUI vergleicht deklarierte Mindestversionen für CMake, Meson, Rust,
  Python und Node mit dem Ziel-Image. Exit-Code 3 bedeutet, dass eine
  deklarierte Anforderung nicht erfüllt ist.
- **Explizite Build-Optionen:** `--define=KEY=VALUE` für CMake/Meson,
  `--feature=NAME` für Cargo und `--without-frontend` für Python-Projekte.
- **Quellintegrität (optional):** Der Klon wird ausfallsicher aktualisiert, mit
  `git fsck` und sauberem Arbeitsbaum geprüft, und der Build-Baum muss zum
  verifizierten Commit passen. `--require-signature` lehnt unsignierte Tags und
  Commits ab; `--isolated-source` baut aus einem `git archive` ohne `.git`,
  Hooks oder lokale Git-Konfiguration. Beides gibt es auch als Kontrollkästchen
  in der GUI.
- **Automatisches Theme**: übernimmt beim Start die Light/Dark-Einstellung des
  Desktops (über die Crate `dark-light`); falls nicht ermittelbar, wird hell
  verwendet. Ein Button oben rechts schaltet **Auto / Hell / Dunkel** um.
- **Automatische Sprache**: Deutsch (`de*`), Türkisch (`tr*`), Spanisch (`es*`)
  oder Französisch (`fr*`) aus `LC_ALL`, `LC_MESSAGES` oder `LANG`, sonst
  Englisch. Ein Dropdown **EN / DE / TR / ES / FR** erlaubt jederzeit den Wechsel.
- **Eingebettete Noto-Sans-/Noto-Sans-Mono-Schriften** stellen türkische
  Sonderzeichen (İ, ı, ğ, Ğ, ş, Ş) und alle spanischen/französischen Akzente
  korrekt dar.
- Automatische Host-Erkennung aus `/etc/os-release` (Arch/CachyOS,
  Ubuntu/Debian, Fedora, openSUSE) mit passenden Installationsbefehlen
  (`pacman -U`, `apt install`, `dnf install`, `zypper install`).
- Automatische Build-System-Erkennung (`Cargo.toml`, `CMakeLists.txt`,
  `meson.build`, Autotools (`configure.ac`), qmake (`.pro`), `go.mod`,
  `pyproject.toml`, `Makefile`).
- Repository-Build-Skripte werden nach Ziel-Distribution ausgewählt; Skripte
  für andere Distributionen oder Betriebssysteme werden ignoriert.
- Live-Log aus dem Container, scrollbar, mit „Log kopieren"-Button.
- Ein Retry mit einer anderen Strategie nutzt den vorhandenen Build-Workspace
  weiter (kein zweiter Clone) und speichert das vorherige fehlgeschlagene Log
  automatisch.
- Auflösung fehlender Abhängigkeiten: Die Compiler-Ausgabe wird nach fehlenden
  Headern, pkg-config-Paketen, CMake-Modulen, Werkzeugen und Linker-Bibliotheken
  durchsucht; das passende Paket wird **im Wegwerf-Container** installiert und
  anschließend geprüft (Header/Modul/Bibliothek muss wirklich vorhanden sein),
  bevor der Build erneut startet (max. 5 Versuche). Nur geprüfte Treffer werden
  dauerhaft gemerkt.
- Fehlerdiagnose: Builds werden klassifiziert (fehlende Abhängigkeit,
  Versions-/ABI-Konflikt, gebündelter Code, Compilerfehler, Paketierungsfehler).
  Fatale ABI- oder Bundled-Finder-Konflikte beenden den Build sofort mit einer
  klaren Versions-/ABI-Diagnose statt weiterer Zufallsversuche.
- Native Pakete: `.pkg.tar.zst` (Arch; direkt erzeugt, vorhandenes `PKGBUILD`
  über `makepkg`), `.deb` (Debian/Ubuntu via `dpkg-deb`), `.rpm`
  (Fedora/openSUSE via `rpmbuild`). Projekte mit eigenem `debian/` oder
  `*.spec` werden mit `dpkg-buildpackage`/`rpmbuild` nach deren Rezept
  paketiert. Ein Ziel-Release lässt sich explizit wählen (`--target=debian:13`,
  `--target=ubuntu:24.04`, `--target=fedora:45`); die GUI bietet dieselbe
  Auswahl als „Ziel-Release". Das Feld ist editierbar: Die Vorlagen nennen das
  offizielle Image samt bedienter Derivate (Mint, Pop!_OS, CachyOS, Manjaro,
  AlmaLinux, Rocky, Slowroll), und jeder gültige Image-Tag lässt sich eintippen.
  Paketdateinamen enthalten das Ziel-Image, zum Beispiel
  `name_1.0_amd64-ubuntu-24.04.deb`, damit sich verschiedene Releases nicht
  gegenseitig überschreiben.
- Optionale vorgebaute Builder-Images (`packaging/builders/build.sh`) bringen
  die komplette Toolchain je Distribution und beschleunigen wiederholte Builds
  um ein Mehrfaches; ohne sie funktioniert alles wie bisher.
- **Ausgabeordner**: Fertige Artefakte landen standardmäßig in
  `~/Downloads/git2pkg`. Die GUI bietet einen nativen Ordnerdialog (`rfd`)
  oder die direkte Eingabe eines Pfads.
- Ergebnis-Aktionen: Ausgabeordner öffnen, Build-Rezept speichern und den
  exakten Installationsbefehl anzeigen, bevor etwas ausgeführt wird. Die
  Installation aus der GUI aktualisiert zuerst den Paketindex (`pacman -Sy`,
  `apt-get update`, `dnf --refresh`, `zypper refresh`), damit veraltete Mirrors
  den Abhängigkeits-Download nicht blockieren; ein verbleibender Mirror-Fehler
  wird mit Hinweis gemeldet.
- Optionaler Headless-Modus: `git2pkg --cli <url> [Optionen]`. Die GUI baut
  immer den Standardbranch des Repositories; `--ref` gibt es nur im
  Headless-CLI. `--release` entfernt den Git-Snapshot-Zusatz aus der
  Paketversion (`2.2.4.g14e6df0` wird zu `2.2.4`); ein abschließender
  Entwicklungs-Marker wie `devel` fällt ebenfalls weg (`2.1.5devel` wird zu
  `2.1.5`). Die GUI bietet denselben Schalter als Checkbox „Paketversion ohne
  Git-Hash“.
- Explizite Build-Optionen in der CLI: `--define=KEY=VALUE` (wiederholbar) für
  CMake/Meson, `--feature=NAME` (wiederholbar) für Cargo und
  `--without-frontend` für Python-Projekte. `--require-signature` verlangt eine
  gültige Git-Signatur, `--isolated-source` baut aus einem `git archive` ohne
  `.git`. `--preflight` prüft die
  deklarierten Mindestversionen und beendet sich mit 0 (erfüllt), 3
  (Anforderung nicht erfüllt) oder 2 (Vorabprüfung fehlgeschlagen).
- Mehrspurige Projekte: Der Scanner protokolliert das Haupt-Build-System und die gefundenen
  Seitenspuren (`[profile] primary=python, side_tracks=[web-frontend:pnpm]`). Ein Web-Frontend in
  `src-ui/` oder `frontend/` wird mit npm, pnpm oder yarn gebaut; die kompilierten Dateien landen im
  Paket (`<python-paket>/static/frontend/` oder `usr/share/<paket>/frontend/`).
  Der Production-Build wird bevorzugt, Source-Maps entfallen, und nur das
  primäre Web-App-Paket erhält die Dateien.
- Die GUI startet immer mit dem erkannten Host-Ziel; Release oder Format aus
  einer früheren Sitzung werden nicht wiederhergestellt. Ein fehlgeschlagener
  `cargo build`, dessen Fehler `--features …` nennt, wird einmal mit genau
  diesen Flags wiederholt.
- Wie git2pkg Schritt für Schritt funktioniert: [`docs/how-it-works.de.md`](docs/how-it-works.de.md).
- Sicherheitsrichtlinie und Meldeweg: [`SECURITY.de.md`](SECURITY.de.md).
- Support vom Maintainer gibt es auf Deutsch, Türkisch und Englisch; die Dokumentation ist auch auf Deutsch, Türkisch, Spanisch und Französisch übersetzt, Support in anderen Sprachen kann aber eingeschränkt sein.
- Gelernte Zuordnungen mit `git2pkg --reset-learning` zurücksetzen (der Git-Repository-Cache bleibt erhalten).
- Gelernte Abhängigkeits-Zuordnungen mit `git2pkg --explain-learning` anzeigen.
- Übernimmt die projekt-eigenen `.desktop`-, Icon-, Manpage- und standardisierten `packaging/`-Dateien (udev, polkit, systemd, sysusers, modprobe); systemd-Units mit fehlendem `Exec`-Pfad werden übersprungen.

## Voraussetzungen

- Rust 1.89+ (zum Bauen aus dem Quellcode)
- Podman (bevorzugt) oder Docker
- Eine grafische Sitzung (Wayland oder X11) für die GUI

## Aus dem Quellcode bauen

```sh
# Einmalig: aktuelle Rust-Toolchain (die Distro-Version ist oft zu alt)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"

git clone https://github.com/hyalcin70/git2pkg.git
cd git2pkg
rustup default stable
cargo build --release
```

`git2pkg` braucht Rust 1.89 oder neuer. Linux Mint 22.3 (Ubuntu 24.04) liefert
1.75, Debian 13 liefert 1.85 - `rustup default stable` sorgt für eine
ausreichend neue Toolchain.

Die GUI startet mit `cargo run --release`, die CLI mit
`cargo run --release -- --cli https://github.com/user/repo`.

## Desktop-Installation

Im Projektordner `./install.sh` ausführen. Das Skript baut die Release-Binary
und fragt dann **wohin** sie kopiert werden soll: in den Projektordner
(Standard), nach `~/Applications`, auf den Desktop oder in einen eigenen Pfad.
Anschließend wird ein Startmenü-Eintrag angeboten. Mit `./uninstall.sh` werden
Binary und Menüeintrag wieder entfernt – der Pfad wird aus der `.desktop`-Datei
gelesen. Der Benutzereintrag heißt `git2pkg (lokaler Build)`: Ist git2pkg bereits
aus einem Paket installiert, bleibt dessen Eintrag zuständig und es wird kein
zweiter angelegt – der Starter startet damit immer die installierte Version.

## Native Pakete

`git2pkg` selbst als reguläres Systempaket für die eigene Distribution bauen.
Alle Rezepte bauen den aktuellen Checkout und setzen Rust 1.89 oder neuer
voraus.

### Arch / CachyOS

```sh
cd packaging
makepkg -sc      # baut das Paket und entfernt src/ und pkg/
# makepkg -sic   # wie oben, anschließend installieren
```

### Debian / Ubuntu

```sh
sudo apt install debhelper dpkg-dev build-essential cargo rustc pkg-config \
  libxkbcommon-dev libwayland-dev libxcb1-dev libxrandr-dev libxi-dev \
  libxcursor-dev libx11-dev libgl1-mesa-dev libatk1.0-dev libgtk-3-dev \
  libasound2-dev
dpkg-buildpackage -us -uc -b
sudo apt install ../git2pkg_*.deb
```

Ist das Rust der Distribution älter als 1.89, vorher die aktuelle stabile
Toolchain mit `rustup` installieren.

### Fedora / RHEL

```sh
sudo dnf install rpm-build rpmdevtools cargo rust pkgconf-pkg-config dnf-plugins-core
sudo dnf builddep packaging/git2pkg.spec
./packaging/build-rpm.sh
sudo dnf install ~/rpmbuild/RPMS/*/git2pkg-*.rpm
```

### openSUSE

```sh
sudo zypper install rpm-build cargo rust pkgconf-pkg-config \
  libxkbcommon-devel wayland-devel libxcb-devel libXrandr-devel \
  libXi-devel libXcursor-devel Mesa-libGL-devel atk-devel gtk3-devel alsa-devel
./packaging/build-rpm.sh
sudo zypper install ~/rpmbuild/RPMS/*/git2pkg-*.rpm
```

## Projektstruktur

```
src/
  main.rs            Einstiegspunkt, GUI- vs. CLI-Start
  cli.rs             Headless-Modus
  core/              reine Logik, keine UI
    distro.rs        /etc/os-release-Auswertung
    detector.rs      Build-System-Erkennung
    resolver.rs      Regex-Fehleranalyse + Suchbefehle
    container.rs     Container-Steuerung und Paketierung
    packaging/       Paket-Backends für Arch/Debian/RPM
  gui/
    app.rs           eframe/egui-Anwendung
    fonts.rs         eingebettete Noto-Schriften
    i18n.rs          EN/DE/TR/ES/FR-Texte, Locale- und Theme-Erkennung
    settings.rs      GUI-Einstellungen (Ausgabeordner, Theme)
assets/              Schriften, Icon, Abhängigkeits-Wissensbasis
scripts/             manueller Smoke-Test-Korpus (Repo-URLs als Argumente)
packaging/           Arch-PKGBUILD, RPM-Spec/Build-Skript und Desktop-Datei
debian/              Debian/Ubuntu-Paketierung (dpkg-buildpackage)
.github/workflows/   CI- und taggesteuerter Release-Workflow
.gitlab-ci.yml       GitLab-CI-Build und -Paketierung
```

## CI / Releases

Ein Tag `v*` löst `.github/workflows/release.yml` aus. Der Job baut die
Linux-`x86_64`-Binary auf `ubuntu-24.04`, erzeugt `git2pkg-linux-x86_64.tar.gz`
samt `.sha256` und hängt beides an das GitHub-Release. Alpha-Tags sind interne
Zwischenstände und werden übersprungen; Beta-, Release-Candidate- und stabile
Tags werden veröffentlicht (Beta/RC als Pre-Releases). `.gitlab-ci.yml` baut
dasselbe Archiv auf GitLab und stellt es als Job-Artefakt bereit.

## Mitwirken & Übersetzungen

Beiträge sind willkommen. [CONTRIBUTING.md](CONTRIBUTING.md) beschreibt den
Pull-Request-Ablauf, `cargo fmt` / `cargo clippy` und neue Build-Systeme.

### Neue Sprache hinzufügen

Alle sichtbaren Texte liegen in `src/gui/i18n.rs`:

1. `Language`-Variante ergänzen und in `Language::ALL` aufnehmen – dieses Array
   steuert das Dropdown in der Toolbar.
2. `Language::detect()` um das Locale-Präfix ergänzen (`de`, `tr`, `es`, `fr`,
   ...) und Kurzcode sowie Label ergänzen.
3. Die Übersetzung in **jeden** `Texts::get(...)`-Aufruf einfügen. Die
   Reihenfolge ist immer `EN, DE, TR, ES, FR, <neue Sprache>`.
4. Prüfen, ob die Schriften in `assets/` die Zeichen der neuen Sprache enthalten.
5. Vor dem PR `cargo fmt`, `cargo clippy` und `cargo test` ausführen.

### Fehlgeschlagenen Build melden

In der GUI mit **Log speichern** die Datei
`git2pkg-build-<repository>-<versuch>.log` im gewählten Ordner ablegen. Ein
fehlgeschlagener CLI-Build lässt `git2pkg-build-<repository>-1.log` im
Build-Workspace unter `~/.cache/git2pkg/builds/` liegen. Ein Issue mit der
Vorlage **Build failure** eröffnen und das **vollständige** Log, die
Repository-URL, das **Ziel-Release** (zum Beispiel `debian:13` oder
`fedora:45`), die Host-Distro und die verwendete Engine (Podman/Docker)
einfügen. Kurz sagen, was das Projekt ist und dass es eine
native Linux-Anwendung ist – Web- und Electron-Apps liegen außerhalb des
unterstützten Umfangs. Ein Screenshot nur der letzten Zeile reicht meist nicht
aus, um eine fehlende Abhängigkeit zu erkennen.

## Unterstützung

Unterstützung ist völlig freiwillig. Wenn dir `git2pkg` Zeit spart, gib dem
Repository einen Stern, teile es, melde einen Fehler mit gespeichertem Log oder
trag eine Übersetzung bei. Es gibt keine Telemetrie und keine Verpflichtung –
das Tool funktioniert unabhängig davon genau gleich.

> [!IMPORTANT]
> **Projektumfang & Ein-Personen-Projekt:** `git2pkg` ist ein unabhängiges Ein-Personen-Freizeitprojekt. Es gibt kein Support-Versprechen und keine garantierte Antwortzeit. Ab der Beta-Phase konzentriert sich der freiwillige Support nach verfügbarer Zeit strikt auf die unterstützten Haupt-Distributionsfamilien (**Arch / CachyOS**, **Debian / Ubuntu / Linux Mint**, **Fedora / Red Hat** und **openSUSE**). Andere Distributionen können funktionieren, gehören aber nicht zur getesteten Support-Matrix.

## Danksagung & Transparenz

Ich hatte die Idee zu diesem Projekt, habe die Richtung vorgegeben, getestet und Fehler analysiert — der eigentliche Quellcode wurde jedoch nahezu vollständig mithilfe von KI-Werkzeugen erstellt. Das möchte ich bewusst offen und ehrlich sagen.

## Lizenz

GPL-3.0-or-later – siehe [LICENSE](LICENSE). Die gebündelten Noto-Sans- und
Noto-Sans-Mono-Schriftdateien in `assets/` stehen unter der SIL Open Font
License 1.1.

## Danksagung

<a href="https://opencode.ai"><img src="assets/badges/opencode-deepseek.svg" alt="OpenCode mit DeepSeek V4.1 Flash 1017" height="28"></a>

`git2pkg` wurde mit Hilfe des KI-Werkzeugs [OpenCode](https://opencode.ai) und dem Modell **DeepSeek V4.1 Flash 1017** geschrieben. Es lief lokal auf dem Rechner des Entwicklers und half beim Schreiben von Code und Tests.

Das fertige Programm selbst enthält keine KI: `git2pkg` arbeitet mit festen Regeln und liefert bei gleicher Eingabe immer dasselbe Ergebnis.
