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
betterdrive preview --folder <dossier>   # aperçu à blanc : ce qu'une synchro ferait, sans rien modifier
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
| Fichier ou dossier renommé ou déplacé localement | Un seul « déplacer » sur le serveur : même élément (historique, partages), aucun envoi ni suppression |
| Renommé des deux côtés | Le serveur l'emporte |
| Renommé localement vers un nom déjà pris sur le serveur | Les deux sont gardés, l'élément local prend un nom de conflit |
| Nom refusé par OneDrive (`" * : < > ? / \ \|`, espace ou point en bord de nom, `CON`, `.lock`, `_vti_`, plus de 255 caractères, chemin de plus de 400) | Signalé avec la raison, laissé en place, jamais renommé ; le reste continue |
| Renommé localement vers un nom refusé | Signalé ; le serveur garde l'ancien nom |
| Deux noms qui ne diffèrent que par les majuscules | Le second est signalé, aucun n'est écrasé |
| `desktop.ini`, `.DS_Store`, `Thumbs.db`, `*.tmp`, `~$*` | Ignorés, comme le client officiel |
| Fichier identique déjà présent des deux côtés | Adopté sans transfert (reprise d'un dossier existant) |

Un test aléatoire (`crates/bd-sync/tests/engine.rs`) applique des modifications
au hasard des deux côtés, synchronise, puis vérifie que les deux arbres sont
identiques et qu'aucun contenu nouveau n'a disparu. `BD_SEEDS=50000` pour une
longue campagne.

Un renommage local est reconnu par l'identifiant de fichier du système (inode).
S'il ne peut pas l'être (identifiant indisponible, fichier modifié et renommé
entre deux parcours), on retombe sur une création suivie d'une suppression.
Dans une même passe, les envois et déplacements partent toujours avant les
suppressions côté serveur : le serveur n'est jamais sans copie du fichier, et
l'ancien élément va dans la corbeille OneDrive (récupérable).

Limites connues : l'identifiant de fichier n'est lu que sous Unix pour
l'instant (identifiant NTFS à brancher pour Windows) ; le disque est parcouru
en entier à chaque passe ; les noms que seul le serveur refuse (`forms` à la
racine d'une bibliothèque SharePoint, `#` et `%` sur d'anciens réglages) ne
sont pas encore signalés proprement.

## Licence

MIT ou Apache-2.0, au choix.
