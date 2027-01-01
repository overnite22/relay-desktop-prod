Relay Desktop 0.4.1

New
- Sessions carried by your Relay server survive a network cut: when the Wi-Fi drops, the computer changes network or a proxy restarts, the session resumes where it stopped, for up to two minutes. Nothing is lost or sent twice, and transfers in progress go on. The status bar tells when the network is cut and when the session is back.
- Quick connections (RDP, SSH, web) can go through your Relay server too, with the same automatic choice as the entries.

Better
- Sending files over SFTP to a distant machine is more than twice as fast.

Both new features need Relay server v1.0.0-beta.8 or later. With an older server, everything works as in 0.4.0.

Good to know
- A restart of the Relay server itself still ends the sessions it carries. Direct sessions are not concerned by the resumption.
- An administrator can keep quick connections off the server with RELAY_QUICK_RELAY=off.

The MSI is not code-signed yet: Windows SmartScreen may show a warning.

---

Nouveautés
- Les sessions qui passent par votre serveur Relay survivent à une coupure du réseau : Wi-Fi qui saute, changement de réseau ou proxy redémarré, la session reprend là où elle s'était arrêtée, jusqu'à deux minutes après. Rien n'est perdu ni envoyé deux fois, et les transferts en cours continuent. La barre d'état indique la coupure puis la reprise.
- Les connexions rapides (RDP, SSH, web) peuvent aussi passer par votre serveur Relay, avec le même choix automatique que les entrées.

Mieux
- L'envoi de fichiers en SFTP vers une machine éloignée est plus de deux fois plus rapide.

Les deux nouveautés demandent un serveur Relay v1.0.0-beta.8 ou plus récent. Avec un serveur plus ancien, tout fonctionne comme en 0.4.0.

Bon à savoir
- Un redémarrage du serveur Relay lui-même termine toujours les sessions qu'il transporte. Les sessions directes ne sont pas concernées par la reprise.
- Un administrateur peut interdire les connexions rapides par le serveur avec RELAY_QUICK_RELAY=off.

Le MSI n'est pas encore signé : SmartScreen peut afficher un avertissement.
