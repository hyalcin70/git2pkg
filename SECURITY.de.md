Sprachen: [English](SECURITY.md) · **Deutsch** · [Türkçe](SECURITY.tr.md) · [Español](SECURITY.es.md) · [Français](SECURITY.fr.md)

# Sicherheitsrichtlinie

`git2pkg` baut nicht vertrauenswürdige Repositories in Containern und erzeugt
native Pakete. Sicherheitsmeldungen werden ernst genommen, aber dies ist ein
kleines, von Maintainern betriebenes Projekt: Die genannten Zeiträume sind
Best-Effort-Zusagen, keine kommerzielle Garantie.

## Unterstützte Versionen

Sicherheitsfixes gibt es für die neueste veröffentlichte Version auf der
[Releases](https://github.com/hyalcin70/git2pkg/releases)-Seite, einschließlich
der aktuellen Beta-Reihe. Ältere Alpha- oder Beta-Stände werden nicht
unterstützt. Bitte prüfe vor der Meldung, ob das Problem mit der neuesten
Version noch auftritt.

## Sicherheitslücke melden

**Bitte kein öffentliches Issue für ein Sicherheitsproblem eröffnen.**

Nutze GitHubs vertrauliche Schwachstellenmeldung:

1. Öffne <https://github.com/hyalcin70/git2pkg/security/advisories/new>.
2. Beschreibe das Problem und ergänze die unten genannten Angaben.
3. Hänge keine fremden Daten, Zugangsdaten oder personenbezogenen Informationen an.

Meldungen können auf Deutsch, Türkisch oder Englisch verfasst werden. Andere
Sprachen sind willkommen, können aber länger dauern.

Wenn das vertrauliche Formular nicht verfügbar ist, eröffne ein minimales
öffentliches Issue und bitte um einen vertraulichen Kanal. Schreibe dort keine
Exploit-Details, betroffenen Hosts oder Proof-of-Concept-Code hinein.

## Diese Angaben helfen

- die Ausgabe von `git2pkg --version`, Host-Distribution und Version,
- die Container-Engine (Podman oder Docker) und ihre Version,
- Zielformat und Image (zum Beispiel `arch`, `debian:13`, `fedora:45`),
- eine minimale Reproduktion: Repository-URL oder ein kleines synthetisches
  Repository, Kommandozeile und der fehlschlagende Schritt,
- beobachtetes und erwartetes Verhalten,
- die Auswirkung: Codeausführung, Pfad-Traversal, Rechteausweitung,
  Datenoffenlegung, Dienstblockade, Paketintegrität und so weiter,
- relevante Logzeilen ohne Geheimnisse, Tokens und persönliche Pfade.

## Was du erwarten kannst

- Eine Eingangsbestätigung innerhalb von etwa sieben Tagen.
- Eine Einschätzung und die nächsten Schritte, nachdem die Meldung reproduziert
  wurde.
- Einen Fix in der nächsten passenden Version; der Zeitplan hängt von Schwere
  und Aufwand ab.
- Koordinierte Offenlegung: Das Advisory erscheint nach einem Fix oder nach
  einer vereinbarten Frist.
- Nennung im Advisory, wenn du das möchtest.
- Keine Bug-Bounty.

## Geltungsbereich

Zum Geltungsbereich gehören Schwachstellen in `git2pkg` selbst, zum Beispiel:

- Kommando-Injection über Repository-URLs, Refs, Paketnamen, Build-Ausgaben
  oder generierte Shell-Skripte,
- Pfad-Traversal oder unsicherer Umgang mit Symlinks in Workspaces, Caches,
  Staging-Bäumen, Logdateien oder Paketinhalten,
- unsichere temporäre Dateien oder Berechtigungen,
- Prüflücken im Lernstand, in exportierten Regeln oder importierten Dateien,
- Container-Aufrufe und Mounts, die Host-Daten offenlegen,
- Offenlegung von Host-Dateien, Zugangsdaten oder Umgebungsvariablen in Logs
  oder Paketen.

Nicht zum Geltungsbereich gehören:

- Schwachstellen in dem Projekt, das gebaut wird — melde sie upstream,
- Schwachstellen in Podman, Docker, dem Kernel oder Distributionspaketen,
- Probleme, die einen bereits kompromittierten Host oder Root-Rechte voraussetzen,
- fehlende Härtung, die keine Vertrauensgrenze überschreitet.

## Quellintegrität

Der Repository-Cache wird ausfallsicher aktualisiert: Ein fehlgeschlagener
`fetch`, Reset oder Clean bricht den Bau ab, `git fsck` und ein sauberer
`git status` müssen bestehen, und der Build-Workspace muss zum verifizierten
Commit passen. Ein angeforderter Ref wird gegen den dafür geholten Commit
geprüft; eine vollständige Commit-ID muss zeichengenau stimmen. Auch das
hostseitige Git ist gehärtet: Hooks und ein repositorygesteuerter
`core.fsmonitor` sind deaktiviert (`-c core.hooksPath=/dev/null
-c core.fsmonitor=false`), und lokale Konfigurationsschlüssel, die einen Befehl
ausführen könnten (`core.sshCommand`, `credential.helper`, `filter.*`,
`submodule.*.update`, Includes), werden vor dem Cache-Update entfernt.

Optionale Härtung:

- `--require-signature` (GUI: „Signierten Tag oder Commit verlangen“) bricht ab,
  wenn `git verify-tag`/`git verify-commit` die Quelle nicht mit einem Schlüssel
  im GPG-Schlüsselbund akzeptiert.
- `--isolated-source` (GUI: „Aus isoliertem Quellbaum bauen“) entpackt den
  verifizierten Commit per `git archive`; der Build-Baum enthält dann kein
  `.git`, keine Hooks und keine lokale Git-Konfiguration. Projekte, die im Build
  `git describe` aufrufen, brauchen den normalen Modus.

Diese Prüfungen belegen, was git2pkg für die angegebene URL geholt hat. Sie
machen einen kompromittierten Upstream nicht vertrauenswürdig und ersetzen
nicht das Signieren des erzeugten Pakets.

## Wichtig: Build-Skripte sind nicht vertrauenswürdig

`git2pkg` führt die Build-Skripte des Projekts in einem Container aus. Der
Container reduziert das Risiko, ist aber keine vollständige Sicherheitsgrenze.
Nutze nach Möglichkeit rootless Podman, baue nur Repositories, denen du
vertraust, und füge keine zusätzlichen Host-Mounts hinzu.

## Safe Harbour

Sicherheitsforschung in gutem Glauben ist willkommen. Greife nicht auf fremde
Daten zu, störe keine Dienste Dritter und teste nicht gegen Infrastruktur, die
dir nicht gehört oder für die du keine Erlaubnis hast.
