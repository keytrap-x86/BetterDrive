// Fenêtre de BetterDrive (GPUI), côté app macOS.
#ifndef BD_APP_H
#define BD_APP_H
#include <stdint.h>

// Lance l'app : ne revient qu'à la fermeture. À appeler depuis le fil principal.
void bd_app_main(void);
// Commande venue de la barre des menus : 0 = montrer la fenêtre, 1 = actualiser.
void bd_app_command(int32_t command);

#endif
