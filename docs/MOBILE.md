# Mobile Phase 1: Android Remote

This is the first Android milestone. It is **not** a mobile player and not an
overlay. It is the existing LiveLink server's phone-first remote UI, made
installable as a standalone Android web app.

What it does:

- view every screen and its queue
- see current channel
- stop / start a screen
- next / previous channel
- play a stream from the cached stream list
- trigger transcription for the current URL
- search available streams

What it does not do yet:

- play video on the phone
- render furigana over phone playback
- sync phone playback progress with desktop

Those are Phase 2 and require owning the phone render surface. That phase is
not started here.

## Use it on your phone

Start LiveLink so it listens on the LAN:

```bash
./target/release/livelink-server --config-dir config --port 3001
```

or:

```bash
./target/release/livelink start --port 3001
```

Find the host LAN IP:

```bash
ip route get 1.1.1.1 | awk '{print $7; exit}'
```

On Android, open:

```text
http://<host-ip>:3001/
```

The page is already phone-first: one column, large controls, safe-area
padding, visibility-aware polling, and a manifest for home-screen install.

## Install as an Android app

Over `http://<host-ip>:3001`, the remote works in a mobile browser, but
Chrome/Android will not offer "Install app" because a service worker needs a
secure context. Use either:

- put LiveLink behind an HTTPS reverse proxy, or
- use `adb reverse tcp:3001 tcp:3001` and open `http://localhost:3001` on the
  phone

Then open the page in Chrome and choose **Add to Home screen** / **Install
app**.

## Service worker scope

`/service-worker.js` caches only the remote shell:

- `/`
- `/index.html`
- `/app.js`
- `/manifest.webmanifest`
- icons

It deliberately does **not** cache Live API reads:

- `/status`
- `/screens`
- `/channels/:screen`
- `/streams`
- `/health`
- `/queues`
- `/tokenize`

That prevents a phone from showing stale screen state.

## Security caveat

The LiveLink HTTP API currently has no auth. For LAN-only use on a trusted
network, that's acceptable. For internet access, put it behind an
authenticating HTTPS reverse proxy and don't expose port 3001 directly.