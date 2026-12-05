// Pont C entre le moteur BetterDrive (Rust) et les intégrations système
// (extension File Provider en Swift, plus tard Cloud Files sous Windows).
//
// Une seule fonction d'appel : la requête et la réponse sont du JSON en UTF-8.
// Requête  : {"op": "...", ...paramètres}
// Réponse  : {"ok": <résultat>}  ou  {"error": "<message>", "code": "<code>"}
#ifndef BETTERDRIVE_H
#define BETTERDRIVE_H

typedef struct BdHandle BdHandle;

// Ouvre la base d'état et le jeton rangés dans `data_dir`. Renvoie NULL en cas
// d'échec ; `bd_last_error` donne alors la raison.
BdHandle *bd_open(const char *data_dir);
void bd_close(BdHandle *handle);

// Exécute une opération. La chaîne renvoyée doit être rendue par `bd_string_free`.
// Peut bloquer (réseau) : ne pas appeler depuis le fil principal.
char *bd_call(BdHandle *handle, const char *request_json);
void bd_string_free(char *s);

// Raison du dernier échec de `bd_open` sur ce fil, à rendre par `bd_string_free`.
char *bd_last_error(void);

#endif
