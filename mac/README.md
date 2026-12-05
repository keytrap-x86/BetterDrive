# BetterDrive pour macOS (prototype)

Une app hôte minimale et une extension File Provider : BetterDrive apparaît
dans le Finder sous « Emplacements », liste le OneDrive sans rien télécharger,
et récupère un fichier quand on l'ouvre. **Lecture seule** : l'extension refuse
toute création, modification ou suppression, et le moteur n'expose aucune
écriture vers OneDrive par ce pont.

## Construire

1. Renseigner `Config.xcconfig` (équipe, identifiant de l'app).
2. `xcodegen generate` dans ce dossier (ou créer le projet à la main avec les
   mêmes réglages que `project.yml`).
3. Construire le schéma `BetterDrive`. Le script `build-rust.sh` compile le
   moteur (`crates/bd-ffi`) en bibliothèque statique.

## Premier lancement

L'app et l'extension partagent un dossier de données dans le conteneur du
groupe d'apps (son chemin s'affiche dans la fenêtre). Il doit contenir
`state.db` et `token.json`, produits par `betterdrive login` puis
`betterdrive scan` avec `--data-dir <ce dossier>`.

Puis : « Activer le dossier dans le Finder ». « Actualiser depuis OneDrive »
relit les changements et prévient le Finder.

## Non vérifié

Ce code a été écrit sans pouvoir être compilé (pas de macOS dans
l'environnement de développement). Le premier build sur un Mac dira ce qu'il
faut corriger.
