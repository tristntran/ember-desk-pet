# Ember API

The Ember server serves Ember on your local network and exposes a small JSON API, so people and scripts on the LAN can check on Ember, interact with it, and control the house through it.

Base URL: `http://<pi-address>:8080`. It answers devices on your local network only, and refuses commands sent from other websites' pages (see Access).

## How it works

- **Ember lives in the server**, in memory, and is saved to `ember_state.json`. It carries on with every screen off.
- **Screens and phones are windows:** the server pushes them Ember's state and events, and they send back actions. No screen is special.
- **Device actions go to Home Assistant** when it's set up in `ember.json`.
- Actions answer right away: `{"ok":true}`, or status 409 with `{"ok":false,"msg":"Ember is full!"}` when Ember says no.

## Reading

| Method | Path | Returns |
|---|---|---|
| GET | `/api` | What's available: pet actions, toys, controllable device domains |
| GET | `/api/ping` | `{ok, brain}` |
| GET | `/api/state` | `pet` (name, mood, stats, friendship, asleep, activity, room, misbehaving, fires, session) and `devices` |
| GET | `/api/stream` | Live updates (Server-Sent Events): `{state, events}` about once a second and whenever something happens. Up to 32 at once |
| GET | `/api/brain` | One full snapshot, as in the stream |
| GET | `/api/log` | The session logbook. Fetch it when `state.logRev` changes |

## Interacting with Ember

`POST /api/pet/<action>` with an optional JSON body. Add `"by": "Kat"` to have the screen credit you.

| Action | Body | Notes |
|---|---|---|
| `feed` | `{"food":"log"\|"pinecone"\|"pepper"}` | Refused if Ember is full or busy. A **pepper** sends Ember into a wild frenzy |
| `play` | `{"toy":"ball"\|"bubbles"\|"music"\|"feather"}` | Refused if Ember is hungry, sleepy or misbehaving |
| `pet` | | Hearts. Doesn't work while Ember is sulking |
| `tidy` | | Ember hates it. Refused while a fire is burning |
| `sleep` / `wake` | | `wake` is refused during a focus session |
| `spray` | | Puts out the biggest fire, or squirts Ember if it's misbehaving |
| `mischief` | | Makes Ember misbehave now, if mischief is turned on |

Screens use `POST /api/act` with `{"action":{"type":"feed","room":"hearth","screen":"<id>","by":"…"}}`, which also takes `play_hit`, `play_end`, `session_start`, `session_stop`, `break_start`, `rest`, `rate`, `prefs` and `rename`.

`GET /api/state` also shows `pet.grudge` (0–100) and `pet.chaos`, how close Ember is to its next misbehaving, in %.

## Karaoke queue

The Pi keeps the queue itself, so it works even when no screen is on. Every screen and phone sees the same list.

| Method | Path | Body | |
|---|---|---|---|
| GET | `/api/karaoke` | | `{current, queue}` |
| POST | `/api/karaoke/join` | `{"name":"Kat","song":"optional"}` | Returns your `position` |
| POST | `/api/karaoke/next` | | Moves the next person in line to the mic |
| POST | `/api/karaoke/remove` | `{"id":"…"}` | |
| POST | `/api/karaoke/clear` | | |

`GET /api` also returns `remote`, the remote's address on your network. The karaoke screen turns it into a QR code.

## Controlling the house

`POST /api/devices/<entity_id>/<service>`. Only devices listed in `ember.json` can be controlled.

| Service | Body | For |
|---|---|---|
| `toggle`, `turn_on`, `turn_off` | `{"brightness_pct": 40}` (lights only) | everything. Apple TV power goes through its remote (wake/sleep) |
| `color` | `{"rgb_color":[255,80,0]}` or `{"color_temp_kelvin":2700}` | Govee lights |
| `set_temperature` | `{"temperature": 72}` | the AC |
| `set_hvac_mode` | `{"hvac_mode":"cool"\|"dry"\|"fan_only"\|"auto"\|"off"}` | the AC |
| `set_fan_mode` | `{"fan_mode":"low"}` | the AC |
| `play_pause`, `play`, `pause`, `next`, `previous` | | Apple TV |
| `volume_up`, `volume_down`, `mute` | | speakers, projector (IR) |
| `volume_set` | `{"volume_level": 0.4}` (0–1) | players that support it |
| `select_source` | `{"source":"Netflix"}` | Apple TV apps, projector or speaker inputs |
| `press` | | IR buttons (`button.*`) |

The server only allows the domains in `EMBER_API_DOMAINS`, which defaults to `light,climate,media_player,button,switch`. Locks and alarms can't be added through it.

### For the screens
| Method | Path | |
|---|---|---|
| GET | `/api/config` | `{ha:{configured,status}, devices, ember, trains}`: your device list and room mapping from `ember.json` (never the token) |
| GET | `/api/ha/states` | Live state of every device in `ember.json` |
| POST | `/api/ha/call` | `{"domain":"light","service":"turn_on","data":{"entity_id":"light.govee_kitchen"}}`. Only the everyday actions for light, climate, media_player, remote, button, switch, fan, scene, script and input_boolean, and only entities in `ember.json`. Any other service or data field (`area_id`, `variables`…) is refused, and so is anything only the server closet lists |

## Examples

```bash
curl http://ember.local:8080/api/state
curl -X POST http://ember.local:8080/api/pet/feed -d '{"by":"Kat"}'
curl -X POST http://ember.local:8080/api/pet/play -d '{"toy":"bubbles","by":"Kat"}'
curl -X POST http://ember.local:8080/api/devices/light.govee_kitchen/toggle
curl -X POST http://ember.local:8080/api/devices/light.govee_living_room/color -d '{"rgb_color":[120,60,255]}'
curl -X POST http://ember.local:8080/api/devices/media_player.living_room_apple_tv/turn_on
curl -X POST http://ember.local:8080/api/devices/media_player.projector/select_source -d '{"source":"HDMI 2"}'
curl -X POST http://ember.local:8080/api/devices/climate.lg_air_conditioner/set_hvac_mode -d '{"hvac_mode":"cool"}'
curl -X POST http://ember.local:8080/api/devices/button.projector_input/press
```

There's also a phone-friendly remote at **`/remote`**.

## Access

Built in, always on:
- **Local network only:** requests from public internet addresses are refused.
- **No DNS rebinding:** the `Host` must be an IP address, `localhost`, a bare name like `ember`, or a local name (`.local`, `.lan`, `.home.arpa`, `.internal`, `.home`). Add other names you use with `EMBER_HOSTNAMES=ember.mydomain.com`.
- **No drive-by commands:** a `POST` whose `Origin` is another site is refused, so a web page someone opens on your Wi-Fi can't control the house. Scripts and `curl` (no `Origin`) work normally.
- **The token stays on the Pi:** it lives in `ember.json`, which is never served, and is only ever sent to a local address (checked on every connection). Artwork links, which contain Home Assistant tokens, are stripped too.
- **No framing:** other sites can't show Ember inside their page to trick you into tapping. Your Home Assistant address can; add others with `"embed_from": ["http://…"]`.
- **No internet except the train board:** the MTA feed is the server's only internet traffic; `"trains": false` in `ember.json` turns that off.

Optional:
- **House key:** set `"api_token": "a long random word"` in `ember.json` (or `EMBER_API_TOKEN`), and nobody can control anything without it. Open each screen once as `http://<pi>:8080/?key=…#hearth`; it's remembered on that device. The phone remote asks for it. Scripts send the header `X-Ember-Token`. This covers every `POST` except `/api/karaoke/join`, so guests can sign up to sing without it (skipping, removing and clearing singers still need it). Reading stays open, and the key travels unencrypted on your network.
- **This machine only:** set `EMBER_HOST=127.0.0.1`.
- **Firewall:** DNS rules don't stop someone from using the Pi's IP address directly. A firewall rule or a separate Wi-Fi network does.
