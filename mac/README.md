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

## État

Le moteur se compile et ses tests passent sur macOS (Apple silicon). Les
sources Swift passent la vérification de types avec Xcode 27.2. L'app n'a pas
encore été construite, signée ni lancée.

Pour inspecter la bibliothèque statique : `nm -gU --no-llvm-bc libbd_ffi.a`
(le `nm` d'Apple ne lit pas le bitcode que rustc y joint).
