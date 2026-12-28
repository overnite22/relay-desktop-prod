Relay Desktop 0.3.0

Update your Relay server first if you use one: snippets, trash, version history and credential history need the matching server.

New
- Web pages in a tab (Microsoft Edge WebView2): address bar, zoom, credentials filled in on the address of the entry only, self-signed certificates accepted once and remembered, private session. An entry can still open in the browser.
- SSH snippets: searchable library in a side panel, variables ({host}, {user}, {?Question}…), keyboard shortcuts, sent to one session or to all of them after confirmation, JSON import / export.
- SSH tunnels: local (-L), remote (-R) and dynamic SOCKS5 (-D), opened with the session or without a terminal, with live state and traffic.
- Trash: deleted entries, folders and credentials can be restored for 30 days (adjustable).
- Version history of entries and folders (20 versions) and of credentials (10 versions, encrypted), with comparison and restore.
- Network tools: ping, traceroute, DNS, ports, TLS certificate (Remote Desktop included), Wake-on-LAN, with an option to wake a machine and wait for it before opening the session.
- Password and passphrase generator.

Fixes
- Keyboard: a dialog opened by another one keeps the keyboard; Escape still works after a confirmation inside a dialog.
- The type filter next to the tree was hidden when the panel was narrow.

Known limits
- The server cannot send a Wake-on-LAN packet from a Docker bridge network; Relay Desktop sends it from your computer.
- Web pages need Microsoft Edge WebView2 (included in Windows 11 and current Windows 10); without it they open in the browser.

The MSI is not code-signed yet: Windows SmartScreen may show a warning.

---

Mettez d'abord à jour votre serveur Relay si vous en utilisez un : extraits, corbeille, historique des versions et des identifiants demandent le serveur correspondant.

Nouveautés
- Pages web dans un onglet (Microsoft Edge WebView2) : barre d'adresse, zoom, identifiant rempli uniquement à l'adresse de l'entrée, certificats auto-signés acceptés une fois et retenus, session privée. Une entrée peut toujours s'ouvrir dans le navigateur.
- Extraits de commandes SSH : bibliothèque avec recherche dans un panneau latéral, variables ({host}, {user}, {?Question}…), raccourcis clavier, envoi à une session ou à toutes après confirmation, import / export JSON.
- Tunnels SSH : local (-L), distant (-R) et dynamique SOCKS5 (-D), ouverts avec la session ou sans terminal, avec état et trafic en direct.
- Corbeille : entrées, dossiers et identifiants supprimés restent récupérables 30 jours (réglable).
- Historique des versions des entrées et des dossiers (20 versions) et des identifiants (10 versions, chiffrées), avec comparaison et restauration.
- Outils réseau : ping, traceroute, DNS, ports, certificat TLS (Bureau à distance compris), Wake-on-LAN, avec une option pour réveiller une machine et l'attendre avant d'ouvrir la session.
- Générateur de mots de passe et de phrases de passe.

Corrections
- Clavier : un dialogue ouvert par un autre garde la saisie ; Échap fonctionne encore après une confirmation dans un dialogue.
- Le filtre par type, à côté de l'arborescence, était caché quand le panneau était étroit.

Limites connues
- Le serveur ne peut pas envoyer de paquet Wake-on-LAN depuis un réseau Docker « bridge » ; Relay Desktop l'envoie depuis votre poste.
- Les pages web demandent Microsoft Edge WebView2 (fourni avec Windows 11 et les Windows 10 à jour) ; sans lui, elles s'ouvrent dans le navigateur.

Le MSI n'est pas encore signé : SmartScreen peut afficher un avertissement.
