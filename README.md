# firefox-core-rust

Graphical browser written in Rust, inspired by the original's
architecture — **not affiliated** with Mozilla or Google, and not the
original program. Developed by an AI agent (حُميد, assistant to Hamza)
with human review.

## Download (v0.3.0)

- Release: https://github.com/owlsfiles-ai/firefox-core-rust/releases/tag/v0.3.0
- Direct: https://github.com/owlsfiles-ai/firefox-core-rust/releases/download/v0.3.0/firefox-core-rust-linux-x86_64.tar.gz

Runtime dependency (Debian/Ubuntu): `sudo apt install libwebkit2gtk-4.1-0 libgtk-3-0`
Then extract and run `./firefox-core-rust` — no arguments opens the browser.

## Directly usable

Tabs (reorder/close, Ctrl+T/W), address+search bar (Ctrl+L, bare
domains, DuckDuckGo search), back/forward/reload/home, bookmarks
(star/Ctrl+D, about:bookmarks), history (about:history), downloads to
~/Downloads, find in page (Ctrl+F), zoom, private tabs (ephemeral,
nothing recorded), session restore, reader mode, print (Ctrl+P),
save page (MHTML), view source, developer inspector (F12),
permissions denied by default, TLS errors stop the load, external
schemes handed to the OS, tracking-parameter stripping with reporting, reader mode, third-party cookies blocked.

## Honest architecture

Our Rust code owns the shell and policy (URL policy, tracking strip /
site isolation, bookmarks/history/session, downloads, reader mode).
Rendering, CSS layout, JavaScript, TLS, media and WebRTC come from
**WebKitGTK** — standing on the giants' shoulders, declared openly.
It is therefore a real daily-usable browser, but not Gecko/Blink and
not feature-identical to Firefox/Chromium: no account sync, no
extension store, no password manager, Linux/GTK first.

CLI kept: `firefox-core-rust browse <url> | js <expr> | url <url> | render <file> | links <file> <base>`

## Build and test

```
sudo apt install libwebkit2gtk-4.1-dev libgtk-3-dev
cargo test        # 12 tests
cargo build --release
```

Verified 2026-12-29 under Xvfb: GUI opened, https://example.com and a
local Arabic page rendered with JS, history/session recorded.

Licence: MPL-2.0.
