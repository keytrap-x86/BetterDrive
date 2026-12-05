# BetterDrive

Client de synchronisation OneDrive léger, écrit en Rust : comptes personnels et
professionnels (SharePoint), fichiers à la demande, Windows et macOS d'abord.

État : **prototype du cœur**, en ligne de commande. Il lit l'arbre distant d'un
OneDrive par le flux delta de Microsoft Graph et le range dans SQLite, sans
jamais tenir l'arbre en mémoire. Rien n'est encore écrit sur le disque de
l'utilisateur ni envoyé vers OneDrive.

## Crates

| Crate | Rôle |
| --- | --- |
| `bd-model` | Types partagés |
| `bd-store` | Base d'état SQLite |
| `bd-auth` | Connexion Microsoft (flux device code pour l'instant) |
| `bd-graph` | Client Graph : delta, `Retry-After`, faux drive de test |
| `bd-sync` | Observateur distant (le reste du moteur à venir) |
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

## Licence

MIT ou Apache-2.0, au choix.
