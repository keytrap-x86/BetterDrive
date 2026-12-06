# BetterDrive pour macOS (prototype)

Une app hôte minimale et une extension File Provider : BetterDrive apparaît
dans le Finder sous « Emplacements », liste le OneDrive sans rien télécharger,
et récupère un fichier quand on l'ouvre.

**Lecture seule par défaut.** Les écritures (créer, modifier, renommer,
déplacer, supprimer depuis le Finder) ne sont possibles que dans un seul
dossier, le « dossier d'écriture », que l'on autorise dans l'app par son chemin
dans OneDrive. Le moteur (`crates/bd-ffi/src/write.rs`) refuse tout le reste
avant le moindre appel réseau, et le dossier d'écriture lui-même ne peut être
ni renommé, ni déplacé, ni supprimé. Garde-fous : jamais d'écrasement d'une
version non vue (eTag), noms refusés par OneDrive signalés, `.DS_Store` et
fichiers `._*` jamais envoyés. Une suppression va dans la corbeille de OneDrive.

Limite connue : le périmètre est jugé d'après l'arbre connu en base. Un dossier
sorti du dossier d'écriture depuis un autre appareil, et pas encore relu, peut
encore être supprimé ou déplacé depuis le Finder.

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

## Distribuer

`./package.sh` fabrique `dist/BetterDrive-<version>.zip` : version optimisée,
universelle (Apple silicon + Intel), signée « Developer ID ». Avec
`NOTARY_PROFILE=<nom>`, l'app est aussi notarisée par Apple, ce qui permet de
l'ouvrir sur n'importe quel Mac sans avertissement. Le profil se crée une fois :
`xcrun notarytool store-credentials <nom> --apple-id <e-mail> --team-id <équipe>`.
La cible Intel de Rust doit être installée : `rustup target add x86_64-apple-darwin`.

Sur le poste de développement, construire avec `xcodebuild` sans
`-derivedDataPath` : macOS lie le dossier du Finder à l'emplacement de
l'extension qui l'a créé, et supprimer cette copie le rend inutilisable.

## Mises à jour

L'app se met à jour avec [Sparkle](https://sparkle-project.org) : elle lit
`appcast.xml` dans la dernière « release » du dépôt `BD_UPDATE_REPO`, vérifie la
signature EdDSA de l'archive, puis se remplace (l'extension du Finder est dans
l'app, elle suit). Ce dépôt doit être public.

Une seule fois : `./package.sh` (pour récupérer les outils dans `dist/tools`),
puis `dist/tools/generate_keys`, et reporter la clé publique affichée dans
`BD_UPDATE_PUBLIC_KEY` (`Config.xcconfig`). La clé privée reste dans le trousseau.

Chaque version : `VERSION=0.0.2 BUILD=2 NOTARY_PROFILE=<profil> PUBLISH=1 ./release.sh`.
Sans `PUBLISH=1`, les deux fichiers à publier sont préparés dans `dist/feed`.

## Fenêtre de l'app

La fenêtre est écrite en Rust avec GPUI (GPUI Kit), dans `crates/bd-app` : le
même code servira sous Windows et Linux. L'app macOS ne garde en Swift que les
services du système (`App/Host.swift`) : dossier du Finder, icône de la barre
des menus, mises à jour, ouverture de session. `build-rust.sh bd-app` compile
la fenêtre et le moteur en `target/xcode/libbd_app.a`, et note dans
`libbd_app.ldflags` les bibliothèques du système à lier.

Pour voir la fenêtre seule, sans Xcode : `cargo run -p bd-app -- --demo`.
