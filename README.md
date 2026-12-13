# OnlinePoker: Texas Hold'em

A serverless multiplayer **No-Limit Texas Hold'em** game for 2–9 players, built with a **Rust (WebAssembly)** engine and **MQTT over WSS / BroadcastChannel** networking.

**Live game (once GitHub Pages is on):** https://thakshak.github.io/OnlinePoker/

## How to play
1. Open the game, enter your name and click **Create table**. You get a 4-character table code.
2. Share the invite link (or the code). Friends open it, or type the code and click **Join**.
3. In the lobby the host can set the starting stack, blinds, turn timer and rebuys, then clicks **Start game**.
4. On your turn: **Fold**, **Check/Call**, or **Raise** with the slider or the Min / ½ Pot / Pot / All-in presets. Keyboard: `F` fold, `C` check/call, `R` raise.
5. After each hand the game pauses on the winner screen. Nothing happens (no timers, no auto-play) until the host clicks **Next hand**. Busted players can rebuy if the host allows it. If a player's turn timer runs out, they check or fold for the rest of that hand only.
6. When a hand ends, a popup in the middle of the screen (it stays up until the next hand; tap **View table** to see the cards) says who won and with what (for example "Alice wins 240 with a Straight (Nine high)"), and every seat shows its chip change (+/-) for that hand.
7. The host can press **End game** in the top bar at any time to quit the game for everyone and go back to the players screen, where players can be added (invite link) or removed before starting again. Chip counts reset and no stats are shown.
8. When the game ends (one player has all the chips, or the host picks **End game & show stats** from the menu), everyone sees the **final stats**: standings with net result, hands won, showdowns won, VPIP/PFR, biggest pot, peak stack and best hand per player; highlight tiles (winner, biggest pot, best hand shown, most hands won); and a chip-count-by-hand chart.
9. Anyone can also **Watch** a table as a spectator (no hole cards shown), e.g. on a TV.

The host's browser runs the game, so **keep the host's tab open**. If the host refreshes, the table is restored from a local snapshot.

## Rules implemented
- Rotating dealer button, small/big blinds, heads-up blind rules (dealer posts the small blind and acts first preflop).
- Preflop, flop, turn, river betting with minimum-raise rules; a short all-in doesn't reopen betting for players who already acted.
- Uncalled bets are returned; main pot and side pots; split pots with odd chips going left of the button.
- Showdown with a 7-card evaluator (best 5 of 7), hand descriptions like "Full House, Kings full of Twos".
- Turn timer (auto check, or fold, for the rest of that hand only); players can choose to sit out from the menu, and can leave mid-hand.

## Local development
```bash
rustup target add wasm32-unknown-unknown
cargo test                                         # engine + hand evaluator tests
./build_pages.sh                                   # builds the static site into ./docs
python3 -m http.server --directory docs 8080       # open http://localhost:8080
```
Two tabs in the same browser talk over BroadcastChannel, so you can test locally with several tabs.

## Deploy
Push to `main`, then in **Settings → Pages** choose *Deploy from a branch*, branch `main`, folder `/docs`. Run `./build_pages.sh` and commit `docs/` whenever you change the code.

## Architecture
| Piece | File | Role |
|---|---|---|
| Hand evaluator | `src/eval.rs` | Card encoding, 5-card scoring, best-of-7, hand names |
| Game engine | `src/game.rs` | Seating, blinds, betting rounds, side pots, showdown, per-player views |
| WASM bridge | `src/wasm_api.rs` | Raw `extern "C"` exports, JSON commands in, JSON views out (no wasm-bindgen) |
| Client | `web/app.js` | Host/guest networking, rendering, controls |

**Networking (host-authoritative, serverless):**
1. Every device connects to the public broker `wss://broker.emqx.io:8084/mqtt` with `mqtt.js`.
2. The host's browser loads `online_poker.wasm` and subscribes to `onlinepoker/holdem/<ROOM>/host`.
3. Guests publish `join` and game commands (`act`, `rebuy`, …) to that host topic.
4. After every change the host computes `view_for_player(id)` and publishes each player's private view only to `onlinepoker/holdem/<ROOM>/to/<PLAYER_ID>`, so hole cards never go to other players. Spectators get a view with no hole cards on `/spectator`.
5. A 5-second heartbeat on `/heartbeat` carries `state_version`; clients that missed an update ask for a resync.
6. Tabs in the same browser use `BroadcastChannel("holdem-table-<ROOM>")` for instant local delivery.

> **Fair play note:** the host's browser holds the deck, so a technical host could read everyone's cards in dev tools. That's fine for friendly games but not cheat-proof.

## License
GPL-3.0, see [LICENSE](LICENSE).
