# Handoff: moving Ember's brain into Rust (work in progress)

Goal: one program owns Ember. Screens and phones are windows that send taps and animate what the brain says.

## Done
- **`core/` (ember-core):** Ember's brain as a pure Rust library with no I/O; the caller passes the time in. It covers stats drift, eating, play (with mini-game "hits" reported by the screen running the game), tidying and grudge, the chaos meter and mischief, fires (ignite, spread, douse, scorch, blaze), sleep and bedtime, focus sessions and breaks, the logbook and ratings, prefs and rename.
  - Loads the old in-page save format, so nothing is lost.
  - `cargo test -p ember-core` runs 13 tests.
  - A WebAssembly entry point (`call(json) -> json`) sits at the bottom of `lib.rs`.
- **`server/`:** runs one Brain in memory.
  - Ticks 4× a second and saves to `ember_state.json` as `{brain, karaoke}`. Older `{full}` saves are migrated.
  - Pushes `{state, events}` to every screen over **`GET /api/stream`** (Server-Sent Events).
  - **`POST /api/act {action}`** for screens; `/api/pet/<action>` for phones and scripts.
  - `/api/brain` returns a snapshot and `/api/log` the logbook (fetch it when `state.logRev` changes).
  - Removed: the lease, the action queue, `/api/actions/*` and `POST /api/state`.
- **`brain.js`:** the brain compiled to WebAssembly and wrapped as one script (`window.EmberBrain.load()`, then `.call({op, now, hour, mday, ...})`). Ops: `init`, `tick`, `act`, `snapshot`, `events`, `log`, `export`. Smoke-tested in Node.

## Done since: the page talks to the server's brain
With the server, `index.html` listens to `/api/stream`, plays events as animations (`onBrainEvent`) and sends everything as actions (`srvAct`, `relay`, `hit`). The lease and queue code is gone.

## Not done yet: the page still has its own brain for when there's no server
Opened as a file or the artifact link, `index.html` still simulates Ember itself and keeps tabs in step with `LOCAL`.
1. Load `brain.js` there instead, run it in one tab, and feed its `{state, events}` through `onBrain()`.
2. Then delete the in-page decay, chaos and fire rules, `LOCAL` and `runAction`.

Also open: petting Mandoo doesn't cheer Ember up when the server is running (send `{type:"nice"}`).

## Building the WebAssembly brain
`brain.yml` rebuilds `brain.js` on every push to `main` that changes `core/`. To build locally:
```bash
rustup target add wasm32-unknown-unknown
cargo build --release -p ember-core --lib --target wasm32-unknown-unknown
python3 tools/make_brain_js.py target/wasm32-unknown-unknown/release/ember_core.wasm > brain.js
```
If you can't download the target, put Rust's `library/` source for your exact `rustc` version in `$(rustc --print sysroot)/lib/rustlib/src/rust/library`. Include the `backtrace` submodule. Then run:
`RUSTC_BOOTSTRAP=1 cargo build --release -p ember-core --lib --target wasm32-unknown-unknown -Zbuild-std=std,panic_abort`
