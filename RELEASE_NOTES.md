Relay Desktop 0.4.0

New
- Connections through your Relay server: away from the network of the server, RDP, SSH, VNC and web sessions reach their machines through it, over HTTPS. There is no VPN to install and the rest of the computer keeps its own network. SFTP, SSH tunnels and bulk commands use it too.
- Automatic by default: direct on the network of the server, through Relay elsewhere, with the other way as a fallback. The choice can be set for a source (Help → Options) and for an entry (Edit → Network).
- Availability lights, "Test the connection" and Wake-on-LAN follow the same way.

This needs Relay server v1.0.0-beta.7 or later. With an older server, sessions open directly as before.

Good to know
- The server only accepts the host and port of the entry (ports 80 and 443 too for a web page) and writes the opening and closing of these connections to its activity log.
- Windows may show a certificate warning for an RDP session carried by the server: the control connects to a local address, not to the name of the machine. Kerberos is not available on this path (NTLM is used).
- VNC and plain HTTP are not encrypted by themselves: the proxy that ends HTTPS in front of the server can read them.
- Quick connections, sessions with an RD gateway, and sessions opened in mstsc, PuTTY or the browser stay direct.

The MSI is not code-signed yet: Windows SmartScreen may show a warning.

---

Nouveautés
- Connexions par votre serveur Relay : hors du réseau du serveur, les sessions RDP, SSH, VNC et web joignent leurs machines à travers lui, en HTTPS. Aucun VPN à installer, et le reste du PC garde son réseau. SFTP, tunnels SSH et commandes en masse en profitent aussi.
- Automatique par défaut : en direct sur le réseau du serveur, par Relay ailleurs, avec l'autre chemin en secours. Le choix se règle pour une source (Aide → Options) et pour une entrée (Modifier → Réseau).
- Les voyants de disponibilité, « Tester la connexion » et le réveil réseau suivent le même chemin.

Il faut un serveur Relay v1.0.0-beta.7 ou plus récent. Avec un serveur plus ancien, les sessions s'ouvrent en direct comme avant.

Bon à savoir
- Le serveur n'accepte que l'hôte et le port de l'entrée (plus 80 et 443 pour une page web) et inscrit l'ouverture et la fin de ces connexions à son journal d'activité.
- Windows peut afficher un avertissement de certificat pour une session RDP passant par le serveur : le contrôle se connecte à une adresse locale, pas au nom de la machine. Kerberos n'est pas disponible sur ce chemin (NTLM est utilisé).
- VNC et HTTP simple ne sont pas chiffrés par eux-mêmes : le proxy qui termine le HTTPS devant le serveur peut les lire.
- Les connexions rapides, les sessions avec une passerelle RD et celles ouvertes dans mstsc, PuTTY ou le navigateur restent directes.

Le MSI n'est pas encore signé : SmartScreen peut afficher un avertissement.
