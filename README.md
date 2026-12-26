# Remoterminator

Your laptop's terminal on your Android phone, from any network.

Tailscale carries the connection (WireGuard, no port forwarding, relayed when a direct path is impossible).
On top of that, the phone and laptop authenticate each other with keys exchanged when you scan a pairing code.

## Set up

You need an Ubuntu laptop with [Tailscale](https://tailscale.com/download/linux) connected, and a phone with Android 10 or later.

1. On the laptop, with [Rust](https://rustup.rs) installed:

       sudo apt install build-essential pkg-config libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev
       git clone https://github.com/Omdeepb69/Remoterminator && cd Remoterminator && ./install.sh

2. On the phone: install the APK from [Releases](https://github.com/Omdeepb69/Remoterminator/releases/latest) and the Tailscale app, and sign in to Tailscale with the laptop's account.
3. On the laptop: `remoterminator pair`, and scan the code in the app.

The agent starts at boot, before login, restarts if it crashes, and keeps the laptop awake while it is on mains power.

## In the app

| | |
|---|---|
| Tap | Keyboard |
| Drag | Scroll, both shell history and full-screen programs |
| Pinch | Text size |
| Hold | Select and copy text |
| Ctrl, Alt | Once: next key. Twice: stays on. Three times: off |
| + | New shell |
| ⋮ | Paste, copy, close shell, forget laptop |

Shells run on the laptop, so they survive lost connections and closing the app. They end if the agent or laptop restarts.

## On the laptop

    remoterminator status          who is connected, and what happened lately
    remoterminator devices         paired phones
    remoterminator revoke <id>     cut off a phone at once (do this if you lose it)

## Security

- The agent listens only on the Tailscale address, never on the public internet or Wi-Fi.
- TLS 1.3 with a pinned certificate; the phone's private key stays in its secure hardware.
- Pairing codes work once and expire after five minutes.
- A paired phone has the same power as you at a terminal. Keep a screen lock on it.
- Typed input is never logged or stored by the agent or the app.

## Develop

    cd agent && cargo test --release
    tests/run.sh                   agent end to end, in an isolated GNOME session
    tests/app.sh DIR               the app's code and screens against a real agent
    cd android && ./gradlew assembleRelease

`android/keystore.properties` and `android/release.jks` sign the app and are not in this repository. Without them the
release build is unsigned. Whoever publishes updates must back them up: a different key means a reinstall.

The agent also contains desktop streaming, file transfer and monitoring. The app does not use them, and phones are
not permitted to unless you run `remoterminator allow`.

The app's font is JetBrains Mono (Nerd Font build), under the [SIL Open Font License 1.1](https://openfontlicense.org).
