A small Windows app that sends all traffic of the computer through your own SSH server (direct SSH only).

- Everything goes through the server: web, DNS and, with `badvpn-udpgw` on the server, UDP. IPv6 and outside DNS are blocked while connected.
- The internet stays blocked if the connection drops, until it is back. It reconnects by itself, also after sleep or a change of network.
- The server's identity is remembered, and the app refuses to connect if it changes.
- Programs such as games, and Iranian sites, can stay outside the tunnel.
- Reads `ssh://` links from Hesam Void for Android.

Unpack the whole ZIP file and start `hesam-void-ssh.exe` (Windows 10 or 11, 64-bit). The app is not code-signed, so Windows may show a warning on the first start: choose **More info > Run anyway**.
