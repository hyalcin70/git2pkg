Langues : [English](how-it-works.md) · [Deutsch](how-it-works.de.md) · [Türkçe](how-it-works.tr.md) · [Español](how-it-works.es.md) · **Français**

# Comment fonctionne git2pkg

`git2pkg` construit un paquet Linux natif (`.pkg.tar.zst`, `.deb`, `.rpm`) ou un
programme unique à partir d'un dépôt Git public. Toute la compilation se déroule
dans un conteneur jetable ; le système hôte n'a besoin ni de compilateur ni de
bibliothèques de compilation. Toutes les décisions suivent des règles fixes :
détection de fichiers, expressions régulières sur la sortie du compilateur et le
gestionnaire de paquets du conteneur. Il n'y a ni IA, ni appel à un LLM, ni
service externe.

Les projets pris en charge sont des applications Linux natives (bureau et ligne
de commande) avec CMake, Meson, Autotools, Cargo, Go, Python, Make ou qmake. Les
chaînes d'outils embarquées/microcontrôleurs, les plugins d'IDE, les applications
mobiles et les applications web sont hors périmètre. Un dépôt public n'implique
pas à lui seul un support Linux : la déclaration officielle du projet fait foi.

## La compilation, étape par étape

1. **Récupérer la source.** Le dépôt est cloné dans un cache durable
   (`~/.cache/git2pkg/repos/repo-<hash>`) et mis à jour sur place. La mise à
   jour échoue en mode strict : un fetch, reset ou clean en échec arrête la
   compilation ; `git fsck` et un `git status` propre sont exigés, et l'arbre de
   travail doit correspondre au commit vérifié. Une référence demandée est
   comparée au commit récupéré pour elle. Avec `--require-signature`, Git doit
   vérifier l'étiquette ou le commit avec une clé de votre trousseau GPG. Avec
   `--isolated-source`, le commit vérifié est extrait avec `git archive` ;
   l'arbre ne contient alors ni `.git`, ni crochets, ni configuration Git
   locale. La version du paquet est résolue depuis le cache vérifié avant
   l'extraction, afin qu'une compilation isolée conserve la version issue de
   l'étiquette. Les projets qui appellent `git describe` pendant la compilation
   ont besoin du mode normal. La compilation travaille sur une copie indépendante
   sous `builds/build-<id>/src`.
2. **Établir un profil.** Un scanner relève la piste principale (système de
   compilation) et les pistes secondaires : un frontend web dans `src-ui/` ou
   `frontend/`, un générateur de documentation, des unités systemd ou des
   complétions shell. Le résultat est journalisé :
   `[profile] primary=python, side_tracks=[web-frontend:pnpm]`.
3. **Démarrer le conteneur.** Podman (préféré) ou Docker lance une image de la
   distribution cible, par exemple `debian:13`, `fedora:45` ou
   `opensuse/tumbleweed`. L'image est jetée ensuite.
4. **Préparer.** Le projet est copié, les outils du système de compilation sont
   installés et les paquets déjà appris sont préinstallés.
5. **Compiler.** L'étape générée configure et compile. En cas d'échec,
   l'auto-réparation commence.
6. **Staging.** Les règles d'installation du projet écrivent dans un répertoire
   de staging ; sans elles, les programmes et bibliothèques compilés sont placés
   de manière générique.
7. **Empaqueter.** Le staging devient le format cible, avec les métadonnées et
   les dépendances d'exécution.
8. **Vérifier.** Le contenu et la capacité de démarrage sont contrôlés : un
   paquet avec une entrée de bureau doit contenir le programme qu'elle nomme.
9. **Nettoyer.** La copie de travail et le cache de compilation disparaissent ;
   le cache de sources reste, sauf suppression explicite.

## Piste principale et pistes secondaires

`git2pkg` ne s'arrête pas au premier système de compilation trouvé. Il
journalise une piste principale et toutes les pistes secondaires :

- **web-frontend** : `src-ui/` ou `frontend/` avec `package.json` ; le
  gestionnaire de paquets vient de `pnpm-lock.yaml`, `yarn.lock` ou du champ
  `packageManager`.
- **docs** : Sphinx (`docs/conf.py`), MkDocs (`mkdocs.yml`) ou Docusaurus.
- **systemd-units** et **shell-completions** depuis les répertoires standard
  `packaging/`.

Les recettes apprises sont enregistrées sous la clé combinée (par exemple
`tracks:python+web-frontend:pnpm:arch`) et aussi sous la piste principale seule.
Un nouveau projet avec la même composition hérite directement de l'expérience ;
un projet avec d'autres pistes secondaires retombe sur la principale.

## Options de compilation et contrôle préalable

Après l'envoi de l'URL, l'interface lit les manifests du projet et ouvre une
fenêtre d'options de compilation avant que la compilation ne démarre :

- **Fonctionnalités Cargo** depuis `[features]` dans `Cargo.toml`.
- **Options CMake** depuis `option(...)` dans `CMakeLists.txt`.
- **Options Meson** depuis `meson.options` ou `meson_options.txt` (options
  booléennes, à choix et de type chaîne).

Les valeurs par défaut du projet restent sélectionnées. Seules les valeurs qui
diffèrent de la valeur par défaut sont transmises : Cargo reçoit `--features`
(et `--no-default-features` lorsqu'une fonctionnalité par défaut a été
décochée), CMake et Meson reçoivent `-DKEY=VALUE`. Les projets uniquement Cargo
n'affichent que leurs cases de fonctionnalités. Les projets Python avec
`src-ui/package.json` ou `frontend/package.json` disposent d'un réglage direct
« Ignorer le frontend Python ». Le repli manuel CMake/Meson est masqué derrière
un lien et n'est affiché que lorsque le projet peut accepter des définitions.

La fenêtre s'ouvre à partir du clone en cache. **Actualiser** ne met à jour le
clone que sur demande, relit les manifests et conserve les choix des options qui
existent encore. L'image cible n'est jamais modifiée et aucun dépôt
supplémentaire n'est ajouté.

**Contrôle préalable** (`--preflight`, ou « Vérifier les prérequis » dans
l'interface) lit les versions minimales déclarées dans CMake, Meson, Cargo,
`pyproject.toml` et un `package.json` de frontend, puis sonde le conteneur
cible. Il signale chaque exigence avec son fichier source et se termine avec :

```text
0  toutes les exigences déclarées sont satisfaites
3  une exigence déclarée n'est pas satisfaite
2  le contrôle préalable lui-même a échoué
```

Le rapport est indicatif. Une chaîne Rust trop ancienne peut encore être réparée
via Rustup pendant la compilation ; le contrôle préalable signale la chaîne de
base de l'image cible, pas l'état après réparation.

## Résolution des dépendances

Les en-têtes, modules pkg-config, modules CMake, outils et bibliothèques de
liaison manquants sont lus dans la sortie du compilateur. `git2pkg` cherche le
paquet de distribution correspondant dans le conteneur, l'installe puis vérifie
que l'artefact manquant existe réellement :

- Un paquet n'est appris que s'il fournit vraiment l'artefact (en-tête, module,
  programme, bibliothèque, configuration CMake).
- Un paquet qui ne fait qu'entraîner le fournisseur ne compte pas comme
  solution ; le véritable propriétaire est déterminé.
- Les candidats inexistants ou qui échouent toujours sont mis en cache négatif
  et bloqués après deux échecs.
- Les dépendances Python (`[project].dependencies`) sont associées à des paquets
  de distribution via une table et une convention de nommage ; avant d'écrire
  les métadonnées, les dépôts configurés sont interrogés. Les entrées
  indisponibles sont retirées et journalisées, jamais écrites comme dépendance
  dure.

Les projets Python sont compilés une fois en wheel, et ce wheel est installé :
pas de seconde compilation des sources. Un frontend web est compilé au préalable
avec npm, pnpm ou yarn en mode production, les source maps sont supprimées et les
fichiers arrivent dans le paquet principal de l'application web Python sous
`static/frontend/` (ou `usr/share/<paquet>/frontend/`). Un `conftest.py` de
premier niveau dans le répertoire du paquet est supprimé pour éviter une
collision entre deux paquets.

## Auto-réparation

Quand une compilation échoue sur une erreur qu'aucun paquet ne peut corriger,
`git2pkg` essaie des hypothèses génériques, uniquement dans le conteneur et
jamais au hasard :

- **Règles déclaratives** de `assets/healing_rules.json` : drapeaux C hérités
  (`-std=gnu17 -fcommon` et diagnostics assouplis), drapeaux C++ hérités,
  `autoreconf -fi`, la politique CMake minimale ou une seule tâche en cas de
  course de parallélisme.
- **Connaissance de structure** : combinaisons vérifiées de paquets et de
  drapeaux par signature technique (famille, système de compilation,
  caractéristiques, modules), réutilisées par les projets de même structure.
- **Recettes** : une stratégie réussie avec sa liste de paquets, exacte pour le
  dépôt et générique pour la signature et la composition des pistes.
- **Fonctionnalités Cargo** : si le message d'erreur nomme lui-même
  `cargo build --features sqlite` (ou `--all-features`), la compilation est
  retentée une fois avec exactement ces drapeaux et ils sont mémorisés dans la
  recette. Un `cargo build --release` normal reste inchangé.
- **Cargo obsolète** : un Cargo de distribution trop ancien pour `edition2024`
  est traité comme un problème de chaîne d'outils et retenté avec le Rust stable
  actuel via Rustup. Les projets Cargo installent `cargo`/`rustc` dès le départ.
- **Métadonnées SUSE obsolètes** : la préparation de base actualise les
  métadonnées de zypper et demande la capacité `pkg-config`, que fournissent
  Leap 15.6 et les versions plus récentes.

Une hypothèse qui fait passer l'erreur est abstraite (chemins, nombres et noms
entre guillemets deviennent des jetons) et enregistrée comme règle vérifiée. Un
projet ultérieur avec la même classe d'erreur l'utilise immédiatement.

### Schémas et migration

Les recettes portent une `recipe_schema_version`, l'ensemble de l'état
d'apprentissage une `schema_version`. Lors d'une mise à jour de `git2pkg` et d'un
changement de version, le chargement migre l'état automatiquement :

```text
[learn] migrated learned state to schema v8 (kept 3 verified rules,
cleared stale recipes/failures)
```

Les règles vérifiées outil → paquet et les règles de réparation vérifiées sont
conservées. Les recettes de compilation, les marqueurs « stratégie échouée »
enregistrés, le cache négatif et les entrées non vérifiées ou manifestement
invalides sont supprimés. Une réinitialisation manuelle après une mise à jour
n'est pas nécessaire.

## Empaquetage

- **Arch/CachyOS** : `.pkg.tar.zst`, assemblé directement depuis
  `.PKGINFO`/`.MTREE` ; un `PKGBUILD` existant est utilisé via `makepkg`.
- **Debian/Ubuntu/Mint** : `.deb` via `dpkg-deb`, dépendances via
  `dpkg-shlibdeps` ; un `debian/` propre au projet est utilisé avec
  `dpkg-buildpackage`.
- **Fedora/RHEL et openSUSE** : `.rpm` via `rpmbuild` ; un `*.spec` propre au
  projet est préféré.
- **Autonome** : le programme compilé sous forme d'un fichier unique.

Les noms de fichiers des paquets incluent l'image cible, par exemple
`name_1.0_amd64-ubuntu-24.04.deb`,
`name-1.0-1.x86_64-fedora-45.rpm` ou
`name-1.0-1-x86_64-opensuse-leap-16.1.pkg.tar.zst`, afin que les artefacts de
versions différentes ne s'écrasent pas.

Les métadonnées (nom, version, description, licence, URL) viennent des manifests
du projet ou des étiquettes Git. Si `HEAD` n'est pas exactement sur une
étiquette, la version reçoit un suffixe d'instantané (`.r<compte>.g<hash>`).
L'option « Version du paquet sans hash Git » (CLI : `--release`, interface :
case à cocher, activée par défaut) retire ce suffixe et un marqueur de
développement final.

Les dépendances d'exécution sont déterminées, pas devinées : bibliothèques liées
directement, thème d'icônes pour les icônes `hicolor`, interpréteur Python pour
les paquets Python et bibliothèques chargées par `dlopen` (en recommandation
seulement). Les paquets Python sont vérifiés auprès des dépôts avant l'écriture
des métadonnées.

## Apprendre et partager

L'état d'apprentissage se trouve dans `~/.config/git2pkg/learned_mappings.json`
et contient les règles de dépendances vérifiées, les règles de réparation, les
blocs de structure, les recettes et le cache négatif. Il grandit à chaque
exécution et résiste aux écritures concurrentes (interface et CLI) ; un fichier
endommagé est mis de côté au lieu d'être écrasé.

Les règles génériques peuvent être partagées via l'interface ou la CLI :

```bash
git2pkg --export-learning rules.json
git2pkg --import-learning rules.json
```

L'export ne contient que du savoir générique — table des paquets, règles de
réparation vérifiées, blocs de structure — sans hachages de dépôt, URL ni
chemins. L'import valide chaque entrée et refuse les URL, la syntaxe shell et les
commandes inconnues.

## Caches et emplacements

- `~/.cache/git2pkg/repos/repo-<hash>` : clones de sources durables, actualisés à
  chaque exécution et nettoyés après 14 jours sans usage ou au-delà de 2 Go /
  20 entrées.
- `~/.cache/git2pkg/builds/build-<id>` : copies de travail temporaires ; les
  répertoires orphelins de plus de 24 heures sont supprimés.
- `~/.config/git2pkg/learned_mappings.json` : l'état d'apprentissage, jamais
  touché par le nettoyage du cache.
- Sortie : `~/Downloads/git2pkg` par défaut, configurable.

Après une compilation réussie, l'interface demande si le cache de sources de ce
dépôt doit être conservé ou supprimé ; la taille est affichée.

## L'interface graphique

- **Barre supérieure** : moteur (Auto/Podman/Docker), langue (EN/DE/TR/ES/FR),
  thème et une fenêtre d'information.
- **Formulaire** : URL du dépôt, format cible, version cible (texte libre avec
  préréglages pour Debian, Ubuntu, Fedora, AlmaLinux/Rocky, openSUSE
  Leap/Tumbleweed et Arch), dossier de sortie, l'option « Version du paquet sans
  hash Git ». La barre supérieure propose un menu « Outils » avec le nombre de
  règles apprises et exporter, importer et réinitialiser. **Vérifier les prérequis** exécute le contrôle
  préalable.
  **Lancer la compilation** ouvre la fenêtre des options de compilation avant le
  démarrage.
- **Vue de compilation** : journal en direct avec lignes colorées, étapes et
  tours.
- **Fenêtre de succès** : installer le paquet (avec actualisation automatique de
  l'index et indication lisible en cas de problème de miroir), ouvrir le dossier
  de sortie ou simplement fermer.
- **Fenêtre d'erreur** : essayer la stratégie suivante ou supprimer directement
  le cache du dépôt.
- **Démarrage** : le format et la version cible sont un état de session ;
  la fenêtre s'ouvre toujours avec la distribution de la machine détectée.

## Ligne de commande

```text
git2pkg --cli <URL> [--format=package|binary] [--target=auto|arch|debian|
        fedora|opensuse] [--target=<famille>:<étiquette>] [--ref=<tag|branch|
        commit>] [--release] [--define=KEY=VALUE] [--feature=NAME]
        [--without-frontend] [--require-signature] [--isolated-source]
        [--preflight]
git2pkg --explain-learning
git2pkg --reset-learning
git2pkg --export-learning <fichier.json>
git2pkg --import-learning <fichier.json>
```

Le mode sans interface écrit l'exécution complète dans un journal
(`git2pkg-build-<repo>-<n>.log`) et se termine avec un code de sortie. Les
journaux de compilation sont volontairement en anglais, afin qu'un rapport
d'erreur reste lisible indépendamment de la langue du bureau.

## Déterminisme, limites et confidentialité

- Pas d'IA, pas d'appel à un LLM, pas d'API externe. Même entrée, mêmes règles.
- Accès réseau uniquement là où la compilation en a besoin : le clone Git, les
  dépôts de la distribution dans le conteneur et — uniquement pour les paquets
  explicitement marqués `vendor` — PyPI.
- Le conteneur est jetable ; le système hôte n'est pas modifié.
- Limites : pas de projets embarqués, mobiles, d'IDE ou d'applications web, pas
  de compilation entre architectures. Ce qui sort de la matrice de support peut
  fonctionner, mais ne fait pas partie du périmètre testé.

## En bref

`git2pkg` prend un dépôt Git, détecte sa façon d'être compilé et ses pistes
secondaires, le compile isolément pour la distribution cible, résout les
dépendances manquantes avec preuve, répare les erreurs de compilation typiques
avec des règles éprouvées et livre un paquet installable. Ce qu'il apprend reste
local, traçable et partageable.
