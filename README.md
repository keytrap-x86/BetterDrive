# BetterDrive

Client de synchronisation OneDrive léger, écrit en Rust : comptes personnels et
professionnels (SharePoint), fichiers à la demande, Windows et macOS d'abord.

État : **prototype du cœur**, en ligne de commande.

- Lecture de l'arbre distant d'un vrai OneDrive par le flux delta de Microsoft
  Graph, rangé dans SQLite sans jamais tenir l'arbre en mémoire (`betterdrive scan`).
- Moteur de synchro bidirectionnel à trois arbres (distant, local, synchronisé),
  testé contre un OneDrive simulé.
- Client Graph complet pour le moteur (téléchargement en flux, envois simples
  et par session, dossiers, suppressions gardées par eTag), testé contre un
  faux serveur HTTP. Aucune commande ne lance encore le moteur sur un vrai
  compte : aucune écriture n'est envoyée à OneDrive.

## Crates

| Crate | Rôle |
| --- | --- |
| `bd-model` | Types partagés |
| `bd-store` | Base d'état SQLite |
| `bd-auth` | Connexion Microsoft (flux device code pour l'instant) |
| `bd-graph` | Client Graph : delta, `Retry-After`, OneDrive simulé pour les tests |
| `bd-hash` | `quickXorHash`, le hash de contenu de OneDrive |
| `bd-sync` | Observateur distant et moteur de réconciliation |
| `betterdrive` | Ligne de commande |

## Essayer

```sh
cargo test --workspace
cargo run --release -p betterdrive -- bench --items 1000000   # sans réseau
```

Contre un vrai compte, il faut une application Entra ID publique (comptes de
tout annuaire et comptes personnels, « flux de client public » autorisé,
permissions déléguées `Files.ReadWrite.All`, `User.Read`, `offline_access`) :

```sh
betterdrive login --client-id <identifiant de l'application>
betterdrive scan      # affiche le pic de mémoire et la taille de la base
betterdrive status
```

## Mesures

Faux drive, sans réseau, Linux x86_64, binaire `--release` :

| Éléments | Pic de mémoire | Base sur disque | Durée |
| --- | --- | --- | --- |
| 100 000 | 25 Mo | 31 Mo | 0,9 s |
| 1 000 000 | 25 Mo | 291 Mo | 7,3 s |

## Règles du moteur

En cas de doute, on garde les deux versions ; rien n'est supprimé définitivement
(les fichiers retirés du dossier vont dans une corbeille BetterDrive).

| Situation | Résultat |
| --- | --- |
| Modifié d'un seul côté | Propagé à l'autre |
| Modifié des deux côtés, contenu identique | Rien à faire |
| Modifié des deux côtés, contenu différent | La version du serveur garde le nom, la version locale devient `nom (conflit PC).ext` |
| Modifié d'un côté, supprimé de l'autre | La version modifiée survit |
| Nouveau fichier dans un dossier supprimé de l'autre côté | Le dossier est recréé avec ce fichier |
| Dossier renommé ou déplacé sur le serveur | Renommé localement, sans retéléchargement |
| Fichier identique déjà présent des deux côtés | Adopté sans transfert (reprise d'un dossier existant) |

Un test aléatoire (`crates/bd-sync/tests/engine.rs`) applique des modifications
au hasard des deux côtés, synchronise, puis vérifie que les deux arbres sont
identiques et qu'aucun contenu nouveau n'a disparu. `BD_SEEDS=50000` pour une
longue campagne.

Limites connues : un renommage local est traité comme une suppression suivie
d'une création ; le disque est parcouru en entier à chaque passe ; pas encore
de gestion de la casse ni des noms interdits par OneDrive.

## Licence

MIT ou Apache-2.0, au choix.
