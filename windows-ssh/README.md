# Hesam Void SSH for Windows

A small app that sends all traffic of a Windows 10 or 11 computer (64-bit) through your own SSH server. It works with direct SSH connections only, and reads the `ssh://` links that Hesam Void for Android shares.

## Use

1. Unpack the whole ZIP file into a folder and start `hesam-void-ssh.exe`. Windows asks for administrator rights, which the virtual network adapter needs.
2. **Server > Add from copied link**, or **Add...** and fill in the form.
3. **Connect**. The first time, the app shows the server's fingerprint; it remembers it and refuses to connect if it ever changes.

While connected, closing the window keeps the app running next to the clock.

## Options

| Option | What it does |
|---|---|
| Block internet if SSH drops | Keeps the internet blocked until the connection is back (on by default). |
| Iranian sites outside the tunnel | Connects to addresses in Iran directly. Those sites see your real address. |
| Programs outside the tunnel | The chosen programs use the normal connection, for example games. |
| UDP port (per server) | For calls and games over UDP, if the server runs `badvpn-udpgw`. |

## What is protected

- All IPv4 traffic and DNS go through the server. IPv6, and DNS to any other server, are blocked while connected. Devices in your own network stay reachable.
- Only modern encryption is accepted: Curve25519 (also combined with the post-quantum ML-KEM or NTRU Prime), AES-GCM or ChaCha20-Poly1305, and Ed25519 or ECDSA keys.
- Passwords and keys are stored encrypted for your Windows account.
- Changes to Windows' network settings belong to the app's adapter and process. They are undone when you disconnect, and by Windows itself if the app crashes. After a crash the internet works normally again, without the tunnel.

Ping (ICMP) cannot travel through SSH, so `ping` gets no answer while connected.

## Development

```
cargo test
cargo build --release --example cli && sudo tests/live.py   # Linux, against OpenSSH
python tests/windows.py <folder>                            # Windows CI runner
```

`src/windows` is the system layer, `src/ui` the window, and the rest the engine, which also runs on Linux for the tests.

`assets/wintun` holds the unmodified, signed Wintun 0.14.1 DLL, (c) WireGuard LLC, under its own license. `assets/iran-ipv4.txt` comes from [ipverse/rir-ip](https://github.com/ipverse/rir-ip) (CC0).
