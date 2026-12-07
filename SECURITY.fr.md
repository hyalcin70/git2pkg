Langues : [English](SECURITY.md) · [Deutsch](SECURITY.de.md) · [Türkçe](SECURITY.tr.md) · [Español](SECURITY.es.md) · **Français**

# Politique de sécurité

`git2pkg` compile des dépôts non fiables dans des conteneurs et produit des
paquets natifs. Les signalements de sécurité sont pris au sérieux, mais il
s'agit d'un petit projet maintenu par ses auteurs : les délais indiqués sont des
objectifs de bonne foi, pas une garantie commerciale.

## Versions prises en charge

Les correctifs de sécurité concernent la dernière version publiée sur la page
[Releases](https://github.com/hyalcin70/git2pkg/releases), y compris la série bêta
actuelle. Les versions alpha ou bêta plus anciennes ne sont pas prises en charge ;
vérifiez si le problème existe encore sur la dernière version avant de signaler.

## Signaler une vulnérabilité

**N'ouvrez pas d'issue publique pour un problème de sécurité.**

Utilisez le signalement privé de vulnérabilités de GitHub :

1. Ouvrez <https://github.com/hyalcin70/git2pkg/security/advisories/new>.
2. Décrivez le problème et joignez les informations ci-dessous.
3. Ne joignez pas de données tierces, d'identifiants ou d'informations personnelles.

Les rapports peuvent être rédigés en allemand, en turc ou en anglais. Les autres
langues sont les bienvenues, mais leur traitement peut prendre plus de temps.

Si le formulaire privé n'est pas disponible, ouvrez une issue publique minimale
demandant un canal privé. N'y mettez pas de détails d'exploitation, d'hôtes
affectés ni de code de preuve de concept.

## Informations à fournir

- la sortie de `git2pkg --version`, la distribution hôte et sa version,
- le moteur de conteneurs (Podman ou Docker) et sa version,
- le format et l'image cibles (par exemple `arch`, `debian:13`, `fedora:45`),
- une reproduction minimale : URL du dépôt ou petit dépôt synthétique, ligne de
  commande et étape en échec,
- le comportement observé et attendu,
- l'impact : exécution de code, traversée de chemin, élévation de privilèges,
  fuite de données, déni de service, intégrité du paquet, etc.,
- les lignes de journal pertinentes, sans secrets, jetons ni chemins personnels.

## Ce à quoi vous pouvez vous attendre

- Un accusé de réception sous environ sept jours.
- Une évaluation et les prochaines étapes après reproduction du rapport.
- Un correctif dans la prochaine version appropriée ; le calendrier dépend de la
  gravité et de la complexité.
- Une divulgation coordonnée : l'avis est publié après un correctif ou un délai
  convenu.
- Une mention dans l'avis si vous le souhaitez.
- Aucune prime de bug n'est proposée.

## Périmètre

Sont concernées les vulnérabilités de `git2pkg` lui-même, par exemple :

- injection de commandes via les URL de dépôt, les refs, les noms de paquets, la
  sortie de compilation ou les scripts shell générés,
- traversée de chemin ou gestion non sûre des liens symboliques dans les espaces
  de travail, caches, arborescences de staging, fichiers journaux ou contenu des
  paquets,
- fichiers temporaires ou permissions non sûrs,
- lacunes de validation dans le stockage d'apprentissage, les règles exportées ou
  les fichiers importés,
- invocation de conteneurs et montages exposant des données de l'hôte,
- fuite de fichiers de l'hôte, d'identifiants ou de variables d'environnement
  dans les journaux ou les paquets.

Hors périmètre :

- les vulnérabilités du projet compilé — signalez-les en amont,
- les vulnérabilités de Podman, Docker, du noyau ou des paquets de la distribution,
- les problèmes nécessitant un hôte déjà compromis ou un accès root,
- le durcissement manquant qui ne franchit pas de frontière de confiance.

## Intégrité de la source

Le cache du dépôt est actualisé en mode strict : un `fetch`, reset ou clean en
échec arrête la compilation, `git fsck` et un `git status` propre doivent
passer, et l'arbre de compilation doit correspondre au commit vérifié. Une
référence demandée est comparée au commit récupéré pour elle, et un identifiant
de commit complet doit correspondre caractère par caractère. Git côté hôte est
également durci : les crochets et un `core.fsmonitor` contrôlé par le dépôt sont
désactivés (`-c core.hooksPath=/dev/null -c core.fsmonitor=false`), et les clés
de configuration locale pouvant exécuter une commande (`core.sshCommand`,
`credential.helper`, `filter.*`, `submodule.*.update`, includes) sont supprimées
avant la mise à jour du cache.

Durcissement facultatif :

- `--require-signature` (interface : « Exiger une étiquette ou un commit
  signé ») refuse la compilation si `git verify-tag`/`git verify-commit`
  n'accepte pas la source avec une clé de votre trousseau GPG.
- `--isolated-source` (interface : « Compiler depuis une arborescence isolée »)
  extrait le commit vérifié avec `git archive` ; l'arbre de compilation ne
  contient alors ni `.git`, ni crochets, ni configuration Git locale. Les
  projets qui appellent `git describe` pendant la compilation ont besoin du mode
  normal.

Ces contrôles prouvent ce que git2pkg a récupéré pour l'URL donnée. Ils ne
rendent pas fiable un amont compromis et ne remplacent pas la signature du
paquet produit.

## Important : les scripts de compilation ne sont pas fiables

`git2pkg` exécute les scripts de compilation du projet dans un conteneur. Le
conteneur réduit le risque mais ne constitue pas une frontière de sécurité
complète. Utilisez Podman sans root lorsque c'est possible, ne compilez que des
dépôts auxquels vous faites confiance et n'ajoutez pas de montages de l'hôte
au-delà de ceux créés par `git2pkg`.

## Sphère de sécurité

La recherche de sécurité de bonne foi est bienvenue. N'accédez pas à des données
qui ne vous appartiennent pas, ne perturbez pas les services de tiers et ne testez
pas une infrastructure que vous ne possédez pas ou pour laquelle vous n'avez pas
d'autorisation.
