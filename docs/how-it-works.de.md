Sprachen: [English](how-it-works.md) · **Deutsch** · [Türkçe](how-it-works.tr.md) · [Español](how-it-works.es.md) · [Français](how-it-works.fr.md)

# Wie git2pkg funktioniert

`git2pkg` baut aus einem öffentlichen Git-Repository ein natives Linux-Paket
(`.pkg.tar.zst`, `.deb`, `.rpm`) oder ein einzelnes Programm. Der komplette Bau
läuft in einem wegwerfbaren Container; das Host-System braucht weder Compiler
noch Build-Bibliotheken. Alle Entscheidungen folgen festen Regeln:
Dateierkennung, reguläre Ausdrücke über Compiler-Ausgaben und der Paketmanager
im Container. Es gibt keine KI, keine LLM-Aufrufe und keine externen Dienste.

Unterstützt werden native Linux-Desktop- und CLI-Projekte mit CMake, Meson,
Autotools, Cargo, Go, Python, Make oder qmake. Embedded-/Mikrocontroller-
Toolchains, IDE-Plugins, mobile Apps und Web-Apps sind außerhalb des Umfangs.
Ein öffentliches Repository allein bedeutet keine Linux-Unterstützung: Die
offizielle Aussage des Projekts entscheidet.

## Der Ablauf eines Baues

1. **Quelle holen.** Das Repository wird in einen dauerhaften Cache
   (`~/.cache/git2pkg/repos/repo-<hash>`) geklont und dort aktualisiert. Das
   Update ist ausfallsicher: Ein fehlgeschlagener Fetch, Reset oder Clean bricht
   den Bau ab; `git fsck` und ein sauberer `git status` sind Pflicht, und der
   Workspace muss zum verifizierten Commit passen. Ein angeforderter Ref wird
   gegen den dafür geholten Commit geprüft. Mit `--require-signature` muss Git
   den Tag oder Commit mit einem Schlüssel im GPG-Schlüsselbund verifizieren.
   Mit `--isolated-source` wird der verifizierte Commit per `git archive`
   entpackt; der Baum enthält dann kein `.git`, keine Hooks und keine lokale
   Git-Konfiguration. Die Paketversion wird vor dem Entpacken aus dem
   verifizierten Cache ermittelt; ein isolierter Build behält damit die vom Tag
   abgeleitete Version. Projekte, die im Build `git describe` aufrufen, brauchen
   den normalen Modus. Der Bau selbst arbeitet auf einer unabhängigen Kopie
   unter `builds/build-<id>/src`.
2. **Profil aufnehmen.** Ein Scanner erfasst die Hauptspur (Build-System) und
   die Seitenspuren daneben, etwa ein Web-Frontend in `src-ui/` oder
   `frontend/`, einen Dokumentationsgenerator, systemd-Units oder
   Shell-Completions. Das Ergebnis steht im Log:
   `[profile] primary=python, side_tracks=[web-frontend:pnpm]`.
3. **Container starten.** Podman (bevorzugt) oder Docker startet ein Abbild der
   Ziel-Distribution, etwa `debian:13`, `fedora:45` oder
   `opensuse/tumbleweed`. Das Abbild wird danach verworfen.
4. **Vorbereiten.** Das Projekt wird kopiert, die Werkzeuge des Build-Systems
   werden installiert, bereits gelernte Pakete vorab eingespielt.
5. **Bauen.** Der generierte Schritt konfiguriert und kompiliert. Schlägt er
   fehl, beginnt die Selbstheilung.
6. **Staging.** Die Installationsregeln des Projekts schreiben in ein
   Staging-Verzeichnis; fehlen sie, werden gebaute Programme und Bibliotheken
   generisch einsortiert.
7. **Paketieren.** Aus dem Staging entsteht das Zielformat samt Metadaten und
   Laufzeitabhängigkeiten.
8. **Prüfen.** Inhalt und Startbarkeit werden geprüft – ein Paket mit
   Desktop-Eintrag muss das dort genannte Programm enthalten.
9. **Aufräumen.** Arbeitskopie und Build-Cache verschwinden; der Quellcode-Cache
   bleibt, sofern er nicht ausdrücklich gelöscht wird.

## Hauptspur und Seitenspuren

`git2pkg` bricht nicht beim ersten gefundenen Build-System ab. Es protokolliert
eine Hauptspur und alle Seitenspuren:

- **web-frontend**: `src-ui/` oder `frontend/` mit `package.json`; der
  Paketmanager ergibt sich aus `pnpm-lock.yaml`, `yarn.lock` oder dem Feld
  `packageManager`.
- **docs**: Sphinx (`docs/conf.py`), MkDocs (`mkdocs.yml`) oder Docusaurus.
- **systemd-units** und **shell-completions** aus den standardisierten
  `packaging/`-Verzeichnissen.

Gelernte Rezepte werden unter dem kombinierten Schlüssel gespeichert (etwa
`tracks:python+web-frontend:pnpm:arch`) und zusätzlich unter der reinen
Hauptspur. Ein neues Projekt mit derselben Kombination erbt die Erfahrungen
direkt; ein Projekt mit anderer Seitenspur greift auf die Hauptspur zurück.

## Build-Optionen und Vorabprüfung

Nach dem Absenden der URL liest die GUI die Projektmanifeste und öffnet vor dem
Build ein Popup mit den Build-Optionen:

- **Cargo-Features** aus `[features]` in `Cargo.toml`.
- **CMake-Optionen** aus `option(...)` in `CMakeLists.txt`.
- **Meson-Optionen** aus `meson.options` oder `meson_options.txt` (Boolesche
  Werte, Auswahl- und Textoptionen).

Die Projektstandards bleiben ausgewählt. Nur vom Standard abweichende Werte
werden weitergegeben: Cargo erhält `--features` (und `--no-default-features`,
wenn ein Standard-Feature abgewählt wurde), CMake und Meson erhalten
`-DKEY=VALUE`. Reine Cargo-Projekte zeigen nur ihre Feature-Checkboxen.
Python-Projekte mit `src-ui/package.json` oder `frontend/package.json` erhalten
einen direkten Schalter „Python-Frontend überspringen“. Der manuelle
CMake-/Meson-Fallback ist hinter einem Link verborgen und erscheint nur, wenn
das Projekt Defines verarbeiten kann.

Das Popup öffnet sich aus dem zwischengespeicherten Clone. **Aktualisieren**
aktualisiert den Clone nur auf Anfrage, liest die Manifeste neu ein und behält
Auswahlen für Optionen, die weiterhin existieren. Das Ziel-Image wird nie
geändert und kein zusätzliches Repository eingebunden.

Die **Vorabprüfung** (`--preflight` oder „Anforderungen prüfen“ in der GUI)
liest die deklarierten Mindestversionen aus CMake, Meson, Cargo,
`pyproject.toml` und einem Frontend-`package.json` und prüft dann den
Ziel-Container. Sie meldet jede Anforderung mit ihrer Quelldatei und beendet
sich mit:

```text
0  alle deklarierten Anforderungen sind erfüllt
3  eine deklarierte Anforderung ist nicht erfüllt
2  die Vorabprüfung selbst ist fehlgeschlagen
```

Der Bericht ist beratend. Eine zu alte Rust-Toolchain lässt sich während des
Builds möglicherweise noch über Rustup heilen; die Vorabprüfung meldet die
Basis-Toolchain des Ziel-Images, nicht den Zustand nach der Heilung.

## Abhängigkeitsauflösung

Fehlende Header, pkg-config-Module, CMake-Module, Werkzeuge und
Linker-Bibliotheken werden aus der Compiler-Ausgabe gelesen. `git2pkg` sucht im
Container nach dem passenden Distributionspaket, installiert es und prüft
danach, ob das fehlende Artefakt wirklich existiert:

- Ein Paket wird nur gelernt, wenn es das Artefakt tatsächlich bereitstellt
  (Header, Modul, Programm, Bibliothek, CMake-Konfiguration).
- Ein Paket, das den Anbieter nur nachzieht, gilt nicht als Lösung; der
  eigentliche Eigentümer wird ermittelt.
- Kandidaten, die nicht existieren oder dauerhaft scheitern, werden negativ
  zwischengespeichert und nach zwei Fehlversuchen gesperrt.
- Python-Abhängigkeiten (`[project].dependencies`) werden über eine Tabelle und
  eine Namenskonvention auf Distributionspakete abgebildet; vor den Metadaten
  wird geprüft, ob die Repositories sie anbieten. Fehlende Einträge werden
  entfernt und protokolliert, nie als harte Abhängigkeit geschrieben.

Python-Projekte werden einmal als Wheel gebaut, und dieses Wheel wird
installiert – kein zweiter Quellbau. Ein Web-Frontend wird vorher mit npm, pnpm
oder yarn im Production-Modus gebaut, Source-Maps werden verworfen, und die
Assets landen im primären Python-Web-App-Paket unter `static/frontend/` (oder
`usr/share/<paket>/frontend/`). Ein oberflächliches `conftest.py` im
Paketverzeichnis wird entfernt, damit zwei Pakete nicht kollidieren.

## Selbstheilung

Schlägt ein Build an einem Fehler fehl, den kein Paket beheben kann, versucht
`git2pkg` generische Hypothesen – nur im Container, nie geraten:

- **Deklarative Regeln** aus `assets/healing_rules.json`: Legacy-C-Flags
  (`-std=gnu17 -fcommon` plus herabgestufte Diagnosen), Legacy-C++-Flags,
  `autoreconf -fi`, die CMake-Policy-Mindestversion oder ein einzelner Job bei
  Parallelitätsfehlern.
- **Strukturwissen**: verifizierte Paket- und Flag-Kombinationen pro technischer
  Signatur (Distribution, Build-System, Merkmale, Module), wiederverwendet von
  Projekten mit gleicher Struktur.
- **Rezepte**: eine erfolgreiche Strategie samt Paketliste, exakt für das
  Repository und generisch für Signatur und Spur-Kombination.
- **Cargo-Features**: Nennt die Fehlermeldung selbst
  `cargo build --features sqlite` (oder `--all-features`), wird der Build genau
  einmal mit diesen Flags wiederholt und merkt sie sich im Rezept. Ein normaler
  `cargo build --release` bleibt unverändert.
- **Veraltetes Cargo**: Ein Distributions-Cargo, das zu alt für `edition2024`
  ist, gilt als Toolchain-Problem und wird mit aktuellem stabilem Rust über
  Rustup wiederholt. Cargo-Projekte installieren `cargo`/`rustc` vorab.
- **Veraltete SUSE-Metadaten**: Das Basis-Setup aktualisiert die
  zypper-Metadaten und fragt die Capability `pkg-config` ab, die Leap 15.6 und
  neuere Releases bereitstellen.

Eine Hypothese, die den Fehler überwindet, wird abstrahiert – Pfade, Zahlen und
Namen in Anführungszeichen werden zu Platzhaltern – und als verifizierte Regel
gespeichert. Ein späteres Projekt mit derselben Fehlerklasse nutzt sie sofort.

### Schemata und Migration

Rezepte tragen eine `recipe_schema_version`, der gesamte Lernstand eine
`schema_version`. Wird `git2pkg` aktualisiert und die Version steigt, migriert
der Ladevorgang den Stand automatisch:

```text
[learn] migrated learned state to schema v8 (kept 3 verified rules,
cleared stale recipes/failures)
```

Verifizierte Tool-zu-Paket-Regeln und verifizierte Heilungsregeln bleiben.
Build-Rezepte, gespeicherte „Strategie fehlgeschlagen“-Sperren, der
Negativ-Cache sowie unverifizierte oder offensichtlich ungültige Einträge werden
verworfen. Ein manuelles Zurücksetzen nach einem Update ist nicht nötig.

## Paketierung

- **Arch/CachyOS**: `.pkg.tar.zst`, direkt aus `.PKGINFO`/`.MTREE` gebaut; ein
  vorhandenes `PKGBUILD` wird über `makepkg` genutzt.
- **Debian/Ubuntu/Mint**: `.deb` über `dpkg-deb`, Abhängigkeiten über
  `dpkg-shlibdeps`; ein projekt-eigenes `debian/` wird mit
  `dpkg-buildpackage` verwendet.
- **Fedora/RHEL und openSUSE**: `.rpm` über `rpmbuild`; ein projekt-eigener
  `*.spec` wird bevorzugt.
- **Standalone**: das gebaute Programm als einzelne Datei.

Paketdateinamen enthalten das Ziel-Image, zum Beispiel
`name_1.0_amd64-ubuntu-24.04.deb`,
`name-1.0-1.x86_64-fedora-45.rpm` oder
`name-1.0-1-x86_64-opensuse-leap-16.1.pkg.tar.zst`, damit sich Artefakte
verschiedener Releases nicht gegenseitig überschreiben.

Metadaten (Name, Version, Beschreibung, Lizenz, URL) kommen aus den Manifesten
des Projekts oder aus Git-Tags. Liegt `HEAD` nicht exakt auf einem Tag, erhält
die Version einen Snapshot-Zusatz (`.r<anzahl>.g<hash>`). Die Option
„Paketversion ohne Git-Hash“ (CLI: `--release`, GUI: Checkbox, standardmäßig
aktiv) entfernt diesen Zusatz und einen abschließenden Entwicklungsmarker.

Laufzeitabhängigkeiten werden ermittelt, nicht geraten: direkt verlinkte
Bibliotheken, das Icon-Theme bei `hicolor`-Icons, der Python-Interpreter bei
Python-Paketen sowie per `dlopen` geladene Bibliotheken (nur als Empfehlung).
Python-Pakete werden vor den Metadaten gegen die Repositories geprüft.

## Lernen und Teilen

Der Lernstand liegt in `~/.config/git2pkg/learned_mappings.json` und enthält
verifizierte Abhängigkeitsregeln, Heilungsregeln, Strukturblöcke, Rezepte und
den Negativ-Cache. Er wächst mit jedem Lauf und ist gegen parallele Schreiber
(GUI und CLI) abgesichert; eine beschädigte Datei wird beiseitegelegt statt
überschrieben.

Die generischen Regeln lassen sich über GUI oder CLI teilen:

```bash
git2pkg --export-learning rules.json
git2pkg --import-learning rules.json
```

Der Export enthält nur generisches Wissen – Pakettabelle, verifizierte
Heilungsregeln, Strukturblöcke – ohne Repository-Hashes, URLs oder Pfade. Der
Import prüft jeden Eintrag und lehnt URLs, Shell-Syntax und unbekannte Befehle
ab.

## Caches und Speicherorte

- `~/.cache/git2pkg/repos/repo-<hash>`: dauerhafte Quellcode-Klone, bei jedem
  Lauf aktualisiert, nach 14 Tagen ohne Nutzung oder oberhalb von 2 GB bzw.
  20 Einträgen bereinigt.
- `~/.cache/git2pkg/builds/build-<id>`: temporäre Arbeitskopien; verwaiste
  Verzeichnisse älter als 24 Stunden werden entfernt.
- `~/.config/git2pkg/learned_mappings.json`: der Lernstand, von der
  Cache-Bereinigung nie berührt.
- Ausgabe: standardmäßig `~/Downloads/git2pkg`, frei wählbar.

Nach einem erfolgreichen Bau fragt die GUI, ob der Quellcode-Cache dieses
Repositories behalten oder gelöscht werden soll; die Größe wird angezeigt.

## Die grafische Oberfläche

- **Kopfzeile**: Engine (Auto/Podman/Docker), Sprache (EN/DE/TR/ES/FR), Theme
  und ein Info-Dialog.
- **Formular**: Repository-URL, Zielformat, Ziel-Release (freies Textfeld mit
  Vorlagen für Debian, Ubuntu, Fedora, AlmaLinux/Rocky, openSUSE
  Leap/Tumbleweed und Arch), Ausgabeordner, die Option „Paketversion ohne
  Git-Hash“. Oben rechts gibt es ein Menü „Extras“ mit der Anzahl gelernter
  Regeln sowie Export, Import und Zurücksetzen. **Anforderungen prüfen** führt die Vorabprüfung aus. **Build
  starten** öffnet
  vor dem Build das Popup mit den Build-Optionen.
- **Build-Ansicht**: Live-Log mit farbigen Zeilen, Schrittanzeige und Runden.
- **Erfolgsdialog**: Paket installieren (mit automatischer Index-Aktualisierung
  und verständlichem Hinweis bei Mirror-Problemen), Ausgabeordner öffnen oder
  nur schließen.
- **Fehlerdialog**: nächste Strategie versuchen oder den Repo-Cache direkt
  löschen.
- **Start**: Zielformat und Ziel-Release sind Sitzungszustand – die Oberfläche
  beginnt immer mit der erkannten Host-Distribution.

## Kommandozeile

```text
git2pkg --cli <URL> [--format=package|binary] [--target=auto|arch|debian|
        fedora|opensuse] [--target=<familie>:<tag>] [--ref=<tag|branch|commit>]
        [--release] [--define=KEY=VALUE] [--feature=NAME]
        [--without-frontend] [--require-signature] [--isolated-source]
        [--preflight]
git2pkg --explain-learning
git2pkg --reset-learning
git2pkg --export-learning <datei.json>
git2pkg --import-learning <datei.json>
```

Der Headless-Modus schreibt den vollständigen Lauf in ein Log
(`git2pkg-build-<repo>-<n>.log`) und beendet sich mit einem Exit-Code.
Build-Logs sind bewusst englisch, damit Fehlerberichte unabhängig von der
Desktop-Sprache lesbar sind.

## Determinismus, Grenzen und Datenschutz

- Keine KI, keine LLM-Aufrufe, keine externen APIs. Gleiche Eingabe, gleiche
  Regeln.
- Netzzugriff nur, wo ein Bau ihn braucht: Git-Klon, Distributions-Repositories
  im Container und – ausschließlich für ausdrücklich als `vendor` markierte
  Pakete – PyPI.
- Der Container ist wegwerfbar; das Host-System wird nicht verändert.
- Grenzen: keine Embedded-, Mobile-, IDE- oder Web-App-Projekte, keine
  Cross-Architektur-Builds. Was außerhalb der Support-Matrix liegt, kann
  funktionieren, ist aber nicht Teil des getesteten Umfangs.

## Kurz gesagt

`git2pkg` nimmt ein Git-Repository, erkennt Bauart und Seitenspuren, baut es
isoliert für die Ziel-Distribution, löst fehlende Abhängigkeiten nachweisbar
auf, heilt typische Build-Fehler mit erprobten Regeln und liefert ein
installierbares Paket. Was es lernt, bleibt lokal, ist nachvollziehbar und lässt
sich teilen.
