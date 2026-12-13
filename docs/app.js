(() => {
  "use strict";

  // ---------------------------------------------------------------------------
  // Identity & URL params
  // ---------------------------------------------------------------------------
  const params = new URLSearchParams(window.location.search);
  const rawRoom = (params.get("room") || "").toUpperCase().replace(/[^A-Z0-9]/g, "");
  let roomCode = rawRoom.length === 4 ? rawRoom : "";
  let isSpectator = params.get("spectator") === "1";

  const newPlayerId = () => "p_" + Math.random().toString(36).slice(2, 10);

  // One player id per tab. The browser's saved id is reused (so a refresh or a
  // reopened link rejoins the same seat), unless another open tab is already
  // using it. Two tabs sharing one id was how a client could end up never
  // receiving its own updates: the host treated both tabs as the same player.
  const TAB_ID = Math.random().toString(36).slice(2);
  const ID_LOCK_KEY = "holdem_player_id_lock";
  const ID_LOCK_STALE_MS = 6000;
  let playerId = sessionStorage.getItem("holdem_tab_player_id");
  if (!playerId) {
    let saved = localStorage.getItem("holdem_player_id");
    if (!saved) {
      saved = newPlayerId();
      localStorage.setItem("holdem_player_id", saved);
    }
    let lock = null;
    try {
      lock = JSON.parse(localStorage.getItem(ID_LOCK_KEY) || "null");
    } catch {
      lock = null;
    }
    const lockedByOtherTab = lock && lock.id === saved && Date.now() - lock.at < ID_LOCK_STALE_MS;
    playerId = lockedByOtherTab ? newPlayerId() : saved;
    sessionStorage.setItem("holdem_tab_player_id", playerId);
  }
  const claimIdLock = () => {
    let lock = null;
    try {
      lock = JSON.parse(localStorage.getItem(ID_LOCK_KEY) || "null");
    } catch {
      lock = null;
    }
    // Only the tab using the browser's saved id holds the lock; tabs with their own fresh id leave it alone.
    if (playerId !== localStorage.getItem("holdem_player_id")) return;
    const free = !lock || lock.tab === TAB_ID || lock.id !== playerId || Date.now() - lock.at >= ID_LOCK_STALE_MS;
    if (free) localStorage.setItem(ID_LOCK_KEY, JSON.stringify({ id: playerId, tab: TAB_ID, at: Date.now() }));
  };
  claimIdLock();
  setInterval(claimIdLock, 2000);
  window.addEventListener("pagehide", () => {
    try {
      const lock = JSON.parse(localStorage.getItem(ID_LOCK_KEY) || "null");
      if (lock && lock.tab === TAB_ID) localStorage.removeItem(ID_LOCK_KEY);
    } catch {
      /* ignore */
    }
  });
  let displayName =
    params.get("name") || localStorage.getItem("holdem_name") || `Player-${playerId.slice(2, 6).toUpperCase()}`;

  // ---------------------------------------------------------------------------
  // State
  // ---------------------------------------------------------------------------
  let currentView = null;
  let clockOffset = 0; // local clock minus host clock
  let toastTimer = null;
  let raiseValue = null;
  let raiseForHand = null;

  // WASM + MQTT-over-WSS + BroadcastChannel transport state
  let wasm = null;
  let mqttClient = null;
  let bc = null;
  let isHostNode = false;
  let hostTransport = null; // "bc" | "mqtt"
  let guestJoinTimer = null;
  let heartbeatTimer = null;
  let guestSyncTimer = null;
  let hostTickTimer = null;
  let lastSyncAt = 0;
  const guestTransports = new Map(); // playerId -> "bc" | "mqtt"

  const MQTT_BROKER_URL = "wss://broker.emqx.io:8084/mqtt";
  const TOPIC_ROOT = "onlinepoker/holdem";

  const encoder = new TextEncoder();
  const decoder = new TextDecoder();

  const $ = (id) => document.getElementById(id);
  const mainStage = $("main-stage");
  const roomCodeLabel = $("room-code-label");
  const nameLabel = $("name-label");
  const copyLinkBtn = $("copy-link-btn");
  const menuBtn = $("menu-btn");
  const endGameBtn = $("end-game-btn");
  const toastBanner = $("toast-banner");

  function updateHeader() {
    roomCodeLabel.textContent = roomCode || "----";
    nameLabel.textContent = isSpectator ? "Spectator" : displayName;
    copyLinkBtn.classList.toggle("hidden", !roomCode);
    menuBtn.classList.toggle("hidden", !currentView || isSpectator);
    endGameBtn.classList.toggle("hidden", !currentView || isSpectator || !currentView.is_host || currentView.phase === "lobby");
  }
  updateHeader();

  function showToast(msg) {
    toastBanner.textContent = msg;
    toastBanner.classList.remove("hidden");
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => toastBanner.classList.add("hidden"), 4000);
  }

  function escapeHtml(s) {
    return String(s ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
  }

  // ---------------------------------------------------------------------------
  // WASM bridge
  // ---------------------------------------------------------------------------
  async function loadWasm() {
    if (wasm) return wasm;
    const response = await fetch("./online_poker.wasm");
    const bytes = await response.arrayBuffer();
    const { instance } = await WebAssembly.instantiate(bytes, {});
    wasm = instance.exports;
    return wasm;
  }

  function writeWasmStr(str) {
    const bytes = encoder.encode(str);
    const ptr = wasm.wasm_alloc(bytes.length);
    new Uint8Array(wasm.memory.buffer, ptr, bytes.length).set(bytes);
    return { ptr, len: bytes.length };
  }

  function readWasmOut() {
    const ptr = wasm.wasm_out_ptr();
    const len = wasm.wasm_out_len();
    return decoder.decode(new Uint8Array(wasm.memory.buffer, ptr, len));
  }

  function wasmInitRoom(code) {
    const r = writeWasmStr(code);
    const seedArr = new Uint32Array(2);
    crypto.getRandomValues(seedArr);
    const seed = (BigInt(seedArr[0]) << 32n) | BigInt(seedArr[1]);
    wasm.wasm_init_room(r.ptr, r.len, seed);
    wasm.wasm_dealloc(r.ptr, r.len);
  }

  function wasmDispatch(pid, cmdObj) {
    wasm.wasm_set_clock(Date.now());
    const p = writeWasmStr(pid);
    const c = writeWasmStr(JSON.stringify(cmdObj));
    const rc = wasm.wasm_dispatch(p.ptr, p.len, c.ptr, c.len);
    wasm.wasm_dealloc(p.ptr, p.len);
    wasm.wasm_dealloc(c.ptr, c.len);
    return { ok: rc === 0, out: readWasmOut() };
  }

  function wasmViewForPlayer(pid) {
    const p = writeWasmStr(pid);
    const rc = wasm.wasm_view_for_player(p.ptr, p.len);
    wasm.wasm_dealloc(p.ptr, p.len);
    const out = readWasmOut();
    return rc === 0 ? JSON.parse(out) : null;
  }

  function wasmViewForSpectator() {
    return wasm.wasm_view_for_spectator() === 0 ? JSON.parse(readWasmOut()) : null;
  }

  function wasmPlayerIds() {
    return wasm.wasm_player_ids() === 0 ? JSON.parse(readWasmOut()) : [];
  }

  function saveHostSnapshot() {
    if (!wasm || !isHostNode || !roomCode) return;
    if (wasm.wasm_export_state() === 0) {
      localStorage.setItem("holdem_host_room", roomCode);
      localStorage.setItem("holdem_host_owner", playerId);
      localStorage.setItem("holdem_host_snapshot", readWasmOut());
    }
  }

  function loadHostSnapshot(code) {
    // Only the host's own player id may restore the table. Otherwise a second tab
    // opened in the host's browser would become a second host for the same room.
    if (localStorage.getItem("holdem_host_room") === code && localStorage.getItem("holdem_host_owner") === playerId) {
      return localStorage.getItem("holdem_host_snapshot");
    }
    return null;
  }

  // ---------------------------------------------------------------------------
  // Topics (per-player isolated topics so nobody receives another's hole cards)
  // ---------------------------------------------------------------------------
  const topicHost = (code) => `${TOPIC_ROOT}/${code}/host`;
  const topicToPlayer = (code, pid) => `${TOPIC_ROOT}/${code}/to/${pid}`;
  const topicSpectator = (code) => `${TOPIC_ROOT}/${code}/spectator`;
  const topicHeartbeat = (code) => `${TOPIC_ROOT}/${code}/heartbeat`;

  // ---------------------------------------------------------------------------
  // Host side
  // ---------------------------------------------------------------------------
  function sendToGuest(pid, payload) {
    const transport = guestTransports.get(pid);
    if (transport === "bc" && bc) {
      bc.postMessage({ to: pid, ...payload });
    } else if (mqttClient && mqttClient.connected) {
      mqttClient.publish(topicToPlayer(roomCode, pid), JSON.stringify(payload), { qos: 1 });
    }
  }

  function publishSpectator() {
    const specView = wasmViewForSpectator();
    if (!specView) return;
    const msg = { type: "state", view: specView, sent_at: Date.now() };
    if (bc) bc.postMessage({ to: "spectator", ...msg });
    if (mqttClient && mqttClient.connected) {
      mqttClient.publish(topicSpectator(roomCode), JSON.stringify(msg), { qos: 1 });
    }
  }

  function broadcastAllViews() {
    saveHostSnapshot();
    for (const pid of wasmPlayerIds()) {
      const view = wasmViewForPlayer(pid);
      if (!view) continue;
      if (pid === playerId) {
        applyStateView(view, Date.now());
      } else {
        sendToGuest(pid, { type: "state", view, sent_at: Date.now() });
      }
    }
    publishSpectator();
  }

  function handleHostCommand(senderId, cmd) {
    const prevIds = wasmPlayerIds();
    const res = wasmDispatch(senderId, cmd);
    if (res.ok) {
      if (cmd.type === "kick_player" && cmd.target_id) {
        sendToGuest(cmd.target_id, { type: "kicked", message: "You were removed from the table by the host." });
        guestTransports.delete(cmd.target_id);
      } else if (cmd.type === "leave") {
        sendToGuest(senderId, { type: "kicked", message: "You left the table." });
        guestTransports.delete(senderId);
      } else if (prevIds.length > 0 && !wasmPlayerIds().includes(senderId)) {
        sendToGuest(senderId, { type: "kicked", message: "You are no longer at this table." });
      }
      broadcastAllViews();
    } else if (res.out === "noop") {
      // Nothing changed (e.g. timer not expired yet).
    } else if (senderId === playerId) {
      showToast(res.out);
    } else {
      sendToGuest(senderId, { type: "error", message: res.out });
    }
  }

  function handleJoin(pid, name, transport) {
    if (!pid) return;
    const res = wasmDispatch(pid, { type: "join", player_id: pid, display_name: name || "Player" });
    if (res.ok) {
      guestTransports.set(pid, transport);
      broadcastAllViews();
    } else if (transport === "bc") {
      bc.postMessage({ to: pid, type: "error", message: res.out });
    } else if (mqttClient && mqttClient.connected) {
      mqttClient.publish(topicToPlayer(roomCode, pid), JSON.stringify({ type: "error", message: res.out }), { qos: 1 });
    }
  }

  function handleSyncRequest(msg) {
    if (msg.spectator) {
      publishSpectator();
      return;
    }
    const pid = msg.from;
    if (!pid) return;
    const view = wasmViewForPlayer(pid);
    if (view) {
      sendToGuest(pid, { type: "state", view, sent_at: Date.now() });
    } else {
      sendToGuest(pid, { type: "kicked", message: "You are no longer at this table." });
    }
  }

  function handleHostInbound(msg, transport) {
    if (!msg || typeof msg !== "object") return;
    if (msg.type === "sync_request") {
      if (msg.from && transport === "mqtt") guestTransports.set(msg.from, transport);
      handleSyncRequest(msg);
    } else if (msg.type === "join") {
      handleJoin(msg.player_id, msg.display_name, transport);
    } else if (msg.from && msg.type !== "check_timeout" && msg.type !== "set_connected") {
      guestTransports.set(msg.from, transport);
      handleHostCommand(msg.from, msg);
    }
  }

  async function startAsHost(code, restoreSnapshot = null) {
    isHostNode = true;
    isSpectator = false;
    roomCode = code;
    updateHeader();
    window.history.replaceState({}, "", `${window.location.pathname}?room=${encodeURIComponent(roomCode)}`);
    mainStage.innerHTML = `<div class="card center-card"><h2>Opening table ${escapeHtml(roomCode)}...</h2><p class="muted">Loading the game engine and connecting to the relay.</p></div>`;

    await loadWasm();
    let restored = false;
    if (restoreSnapshot) {
      const s = writeWasmStr(restoreSnapshot);
      restored = wasm.wasm_import_state(s.ptr, s.len) === 0;
      wasm.wasm_dealloc(s.ptr, s.len);
    }
    if (!restored) {
      wasmInitRoom(roomCode);
      wasmDispatch(playerId, { type: "join", player_id: playerId, display_name: displayName });
    }
    broadcastAllViews();

    if ("BroadcastChannel" in window) {
      bc = new BroadcastChannel(`holdem-table-${roomCode}`);
      bc.onmessage = (ev) => {
        const msg = ev.data;
        if (!msg || typeof msg !== "object" || msg.to || msg.type === "heartbeat") return;
        handleHostInbound(msg, "bc");
      };
    }

    if (typeof mqtt === "undefined") {
      showToast("Could not load the network library; only tabs in this browser can join.");
      startHostTimers();
      return;
    }
    mqttClient = mqtt.connect(MQTT_BROKER_URL, {
      clientId: `holdem_host_${roomCode}_${Math.random().toString(36).slice(2, 7)}`,
      clean: true,
      reconnectPeriod: 2500,
    });
    mqttClient.on("connect", () => {
      mqttClient.subscribe(topicHost(roomCode), { qos: 1 }, (err) => {
        if (!err) {
          showToast(restored ? `Table ${roomCode} restored after refresh.` : `Table ${roomCode} is open. Share the invite link!`);
          broadcastAllViews();
        }
      });
    });
    mqttClient.on("message", (_topic, payload) => {
      let msg;
      try {
        msg = JSON.parse(payload.toString());
      } catch {
        return;
      }
      handleHostInbound(msg, "mqtt");
    });
    mqttClient.on("error", (err) => showToast(`Relay error: ${err.message || err}`));
    startHostTimers();
  }

  function startHostTimers() {
    // 5-second heartbeat so guests detect a missed state update and resync.
    clearInterval(heartbeatTimer);
    heartbeatTimer = setInterval(() => {
      if (!currentView) return;
      const hb = { type: "heartbeat", version: currentView.state_version };
      if (bc) bc.postMessage(hb);
      if (mqttClient && mqttClient.connected) {
        mqttClient.publish(topicHeartbeat(roomCode), JSON.stringify(hb), { qos: 0 });
      }
    }, 5000);

    // 1-second tick drives the turn timer.
    clearInterval(hostTickTimer);
    hostTickTimer = setInterval(() => {
      if (currentView && currentView.phase === "betting" && currentView.turn_deadline_ms) {
        handleHostCommand(playerId, { type: "check_timeout" });
      }
    }, 1000);
  }

  // ---------------------------------------------------------------------------
  // Guest side
  // ---------------------------------------------------------------------------
  function applyStateView(view, sentAt) {
    lastSyncAt = Date.now();
    // The host stamps sent_at with its own clock; local - host ≈ now - sent_at (ignoring latency).
    if (sentAt) clockOffset = Date.now() - sentAt;
    const handKey = `${view.hand_number}-${view.street}-${view.current_bet}`;
    if (raiseForHand !== handKey) {
      raiseValue = null;
      raiseForHand = handKey;
    }
    const wasMyTurn = currentView && currentView.your_turn;
    // A resync that carries the version we already show changes nothing; skip the
    // re-render so an open raise slider or the stats chart hover isn't reset.
    const unchanged = currentView && currentView.state_version === view.state_version && currentView.room_code === view.room_code;
    currentView = view;
    if (unchanged) return;
    if (view.your_turn && !wasMyTurn && document.visibilityState !== "visible") {
      document.title = "Your turn! - Hold'em";
    } else if (!view.your_turn) {
      document.title = "Online Poker: Texas Hold'em";
    }
    updateHeader();
    render();
    maybeShowWinPopup(view);
  }

  // ---------------------------------------------------------------------------
  // Hand winner popup
  // ---------------------------------------------------------------------------
  let lastPopupHand = null;
  const winPopup = $("win-popup");

  // "Straight, Nine high" -> "a Straight (Nine high)"; "Pair of Kings" -> "a Pair of Kings".
  function handPhrase(desc) {
    if (!desc) return "";
    const [cat, ...rest] = desc.split(", ");
    const detail = rest.join(", ");
    const article = /^(Straight|Flush|Full House|Pair|Royal Flush)/.test(cat) ? "a " : "";
    return `${article}${cat}${detail ? ` (${detail})` : ""}`;
  }

  function maybeShowWinPopup(view) {
    const r = view.last_result;
    // The popup stays up for the whole pause between hands and goes away when
    // the host deals the next one.
    if (view.phase !== "hand_complete" || !r || !r.pots.length) {
      winPopup.classList.add("hidden");
      return;
    }
    if (lastPopupHand === `${view.room_code}#${r.hand_number}`) return;
    lastPopupHand = `${view.room_code}#${r.hand_number}`;

    const nameOf = (id) => {
      const seat = view.seats.find((s) => s.id === id);
      return seat ? (seat.is_you ? "You" : seat.name) : "?";
    };
    const youWon = r.pots.some((p) => p.winners.includes(view.you_id));
    const lines = r.pots.map((pot, i) => {
      const names = pot.winners.map(nameOf);
      const who = names.length > 1 ? names.join(" & ") : names[0];
      const solo = names.length === 1;
      const verb = names.length > 1 ? "split" : who === "You" ? "win" : "wins";
      const potLabel = r.pots.length > 1 ? (i === 0 ? " the main pot" : ` side pot ${i}`) : " the pot";
      const how = r.showdown ? ` with ${handPhrase(pot.hand)}` : "";
      return { who, text: `${verb}${potLabel} of ${chips(pot.amount)}${how}`, solo };
    });
    const main = lines[0];
    const winnerId = r.pots[0].winners[0];
    const shown = r.shown.find((h) => h.player_id === winnerId);
    const cards = r.showdown && shown && r.pots[0].winners.length === 1 ? miniCards(shown.best_five) : "";

    winPopup.innerHTML = `
      <div class="win-card ${youWon ? "you-won" : ""}">
        <div class="win-title">${escapeHtml(main.who)}</div>
        <div class="win-text">${escapeHtml(main.text)}</div>
        ${r.showdown ? "" : `<div class="win-sub">Everyone else folded</div>`}
        ${cards ? `<div class="win-cards">${cards}</div>` : ""}
        ${lines
          .slice(1)
          .map((l) => `<div class="win-sub">${escapeHtml(l.who)} ${escapeHtml(l.text)}</div>`)
          .join("")}
        <div class="win-actions">
          ${
            view.is_host
              ? `<button id="popup-next-btn" class="btn btn-gold" type="button">Next hand</button>`
              : `<div class="win-sub">Waiting for the host to deal the next hand.</div>`
          }
          <button id="popup-hide-btn" class="btn btn-ghost btn-sm" type="button">View table</button>
        </div>
      </div>`;
    winPopup.classList.remove("hidden");
    $("popup-next-btn")?.addEventListener("click", () => sendCmd({ type: "next_hand" }));
    $("popup-hide-btn").addEventListener("click", () => winPopup.classList.add("hidden"));
  }

  function sendCmd(cmd) {
    if (isSpectator) {
      showToast("Spectators can't act.");
      return;
    }
    if (isHostNode) {
      handleHostCommand(playerId, cmd);
    } else if (hostTransport === "bc" && bc) {
      bc.postMessage({ from: playerId, ...cmd });
    } else if (hostTransport === "mqtt" && mqttClient && mqttClient.connected) {
      mqttClient.publish(topicHost(roomCode), JSON.stringify({ from: playerId, ...cmd }), { qos: 1 });
    } else {
      showToast("Connecting to the host...");
    }
  }

  function requestResync() {
    if (isHostNode || !roomCode) return;
    // Until the first state arrives we are not seated yet, so ask to join again
    // (joining is idempotent). A bare sync_request from an unknown player would
    // get us bounced back to the start screen.
    const payload = isSpectator
      ? { type: "sync_request", spectator: true }
      : currentView
      ? { type: "sync_request", from: playerId }
      : { type: "join", player_id: playerId, display_name: displayName };
    if (hostTransport === "bc" && bc) {
      bc.postMessage(payload);
    } else if (mqttClient && mqttClient.connected) {
      mqttClient.publish(topicHost(roomCode), JSON.stringify(payload), { qos: 0 });
    }
  }

  function generateRoomCode() {
    const chars = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    const arr = new Uint8Array(4);
    crypto.getRandomValues(arr);
    return Array.from(arr, (b) => chars[b % chars.length]).join("");
  }

  function resetToRoomGate(notice) {
    clearTimeout(guestJoinTimer);
    clearInterval(guestSyncTimer);
    clearInterval(heartbeatTimer);
    clearInterval(hostTickTimer);
    if (mqttClient) mqttClient.end(true);
    if (bc) bc.close();
    mqttClient = null;
    bc = null;
    currentView = null;
    winPopup.classList.add("hidden");
    hostTransport = null;
    isHostNode = false;
    isSpectator = false;
    roomCode = "";
    window.history.replaceState({}, "", window.location.pathname);
    updateHeader();
    if (notice) showToast(notice);
    renderRoomGate();
  }

  function joinAsGuest(code, spectatorMode = false) {
    isHostNode = false;
    isSpectator = spectatorMode;
    roomCode = code;
    updateHeader();
    const qs = isSpectator ? `?room=${encodeURIComponent(roomCode)}&spectator=1` : `?room=${encodeURIComponent(roomCode)}`;
    window.history.replaceState({}, "", `${window.location.pathname}${qs}`);

    mainStage.innerHTML = `
      <div class="card center-card">
        <h2>${isSpectator ? "Watching" : "Joining"} table ${escapeHtml(roomCode)}...</h2>
        <p id="join-status-text" class="muted">Connecting to the host...</p>
        <button id="back-to-gate-btn" class="btn btn-secondary" type="button">Back</button>
      </div>`;
    $("back-to-gate-btn").addEventListener("click", () => resetToRoomGate());

    const myBcName = isSpectator ? "spectator" : playerId;
    const joinPayload = isSpectator
      ? { type: "sync_request", spectator: true }
      : { type: "join", player_id: playerId, display_name: displayName };

    const onGuestMessage = (msg, transport) => {
      if (msg.type === "kicked") {
        resetToRoomGate(msg.message);
      } else if (msg.type === "error") {
        showToast(msg.message);
      } else if (msg.type === "state") {
        hostTransport = transport;
        clearTimeout(guestJoinTimer);
        applyStateView(msg.view, msg.sent_at);
      }
    };

    if ("BroadcastChannel" in window) {
      bc = new BroadcastChannel(`holdem-table-${roomCode}`);
      bc.onmessage = (ev) => {
        const msg = ev.data;
        if (!msg) return;
        if (msg.type === "heartbeat") {
          if (!currentView || msg.version !== currentView.state_version) requestResync();
          return;
        }
        if (msg.to !== myBcName) return;
        onGuestMessage(msg, "bc");
      };
      bc.postMessage(joinPayload);
    }

    startGuestSyncTimer();
    if (typeof mqtt === "undefined") {
      showToast("Could not load the network library; only tabs in this browser can connect.");
      return;
    }
    mqttClient = mqtt.connect(MQTT_BROKER_URL, {
      clientId: `holdem_${isSpectator ? "tv" : "guest"}_${playerId}_${Math.random().toString(36).slice(2, 7)}`,
      clean: true,
      reconnectPeriod: 2500,
    });

    let attempts = 0;
    const sendMqttJoin = () => {
      if (hostTransport === "bc" || currentView) return;
      attempts += 1;
      const statusEl = $("join-status-text");
      if (statusEl) statusEl.textContent = `Connecting to table ${roomCode} (attempt ${attempts})...`;
      mqttClient.publish(topicHost(roomCode), JSON.stringify(joinPayload), { qos: 1 });
      if (attempts < 5) {
        guestJoinTimer = setTimeout(sendMqttJoin, 2500);
      } else if (statusEl) {
        statusEl.textContent = `No answer from table ${roomCode}. Check the code, and make sure the host's tab is open.`;
      }
    };

    const myTopic = isSpectator ? topicSpectator(roomCode) : topicToPlayer(roomCode, playerId);
    mqttClient.on("connect", () => {
      if (hostTransport === "bc") return;
      mqttClient.subscribe([myTopic, topicHeartbeat(roomCode)], { qos: 1 }, (err) => {
        if (err) return;
        if (currentView) requestResync();
        else sendMqttJoin();
      });
    });
    mqttClient.on("message", (topic, payload) => {
      if (hostTransport === "bc") return;
      let msg;
      try {
        msg = JSON.parse(payload.toString());
      } catch {
        return;
      }
      if (topic === topicHeartbeat(roomCode)) {
        if (msg.type === "heartbeat" && (!currentView || msg.version !== currentView.state_version)) requestResync();
        return;
      }
      onGuestMessage(msg, "mqtt");
    });
    mqttClient.on("error", (err) => showToast(`Network error: ${err.message || err}`));
    mqttClient.on("offline", () => showToast("Connection lost. Reconnecting..."));
  }

  function startGuestSyncTimer() {
    // Fallback: resync if nothing arrived for a while.
    clearInterval(guestSyncTimer);
    guestSyncTimer = setInterval(() => {
      if (!currentView || Date.now() - lastSyncAt >= 5000) requestResync();
    }, 5000);
  }

  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") {
      requestResync();
      if (currentView && !currentView.your_turn) document.title = "Online Poker: Texas Hold'em";
    }
  });
  window.addEventListener("focus", requestResync);

  // ---------------------------------------------------------------------------
  // Header buttons & modals
  // ---------------------------------------------------------------------------
  function inviteUrl() {
    return `${window.location.origin}${window.location.pathname}?room=${encodeURIComponent(roomCode)}`;
  }

  copyLinkBtn.addEventListener("click", () => {
    navigator.clipboard?.writeText(inviteUrl());
    showToast(`Invite link for table ${roomCode} copied.`);
  });
  // Hand rankings with real cards; cards that don't make the hand (kickers) are dimmed.
  const HAND_RANKINGS = [
    ["Royal Flush", "A, K, Q, J, 10, all of the same suit", ["As", "Ks", "Qs", "Js", "Ts"], 5],
    ["Straight Flush", "Five cards in a row, all of the same suit", ["Th", "9h", "8h", "7h", "6h"], 5],
    ["Four of a Kind", "Four cards of the same rank", ["Qh", "Qs", "Qd", "Qc", "5d"], 4],
    ["Full House", "Three of a kind plus a pair", ["Ad", "As", "Ah", "7c", "7d"], 5],
    ["Flush", "Any five cards of the same suit", ["Ad", "Jd", "8d", "5d", "7d"], 5],
    ["Straight", "Five cards in a row (A-2-3-4-5 counts too)", ["Th", "9s", "8d", "7c", "6s"], 5],
    ["Three of a Kind", "Three cards of the same rank", ["Qh", "Qs", "Qd", "7c", "6s"], 3],
    ["Two Pair", "Two different pairs", ["Jh", "Jc", "9d", "9c", "2d"], 4],
    ["Pair", "Two cards of the same rank", ["Qs", "Qh", "6h", "9c", "2d"], 2],
    ["High Card", "No combination; the highest card plays", ["Ah", "Qs", "6s", "5d", "Tc"], 1],
  ];

  function rankCardHtml(code, dim) {
    const r = code[0] === "T" ? "10" : code[0];
    const su = code[1];
    const red = su === "h" || su === "d" ? "red" : "black";
    return `<div class="rcard ${red} ${dim ? "dim" : ""}"><span class="rc-rank">${r}</span><span class="rc-suit">${SUITS[su]}</span></div>`;
  }

  const renderRankings = () => {
    if ($("rank-list").childElementCount) return;
    $("rank-list").innerHTML = HAND_RANKINGS.map(
    ([name, desc, cards, used], i) => `
      <div class="rank-row">
        <div class="rank-text">
          <div class="rank-name"><span class="rank-no">${i + 1}</span>${name}</div>
          <div class="rank-desc">${desc}</div>
        </div>
        <div class="rank-cards">${cards.map((c, k) => rankCardHtml(c, k >= used)).join("")}</div>
      </div>`
    ).join("");
  };

  $("help-btn").addEventListener("click", () => {
    renderRankings();
    $("help-modal").classList.remove("hidden");
  });
  $("close-help-btn").addEventListener("click", () => $("help-modal").classList.add("hidden"));
  $("log-btn").addEventListener("click", () => {
    $("log-panel").classList.toggle("hidden");
    renderLog();
  });
  $("close-log-btn").addEventListener("click", () => $("log-panel").classList.add("hidden"));
  function quitToPlayers() {
    if (window.confirm("End this game for everyone and go back to the players screen? Chip counts are reset and no stats are shown.")) {
      sendCmd({ type: "reset_game" });
      $("menu-modal").classList.add("hidden");
    }
  }
  endGameBtn.addEventListener("click", quitToPlayers);

  menuBtn.addEventListener("click", () => {
    renderMenu();
    $("menu-modal").classList.remove("hidden");
  });
  $("close-menu-btn").addEventListener("click", () => $("menu-modal").classList.add("hidden"));
  for (const modal of document.querySelectorAll(".modal")) {
    modal.addEventListener("click", (e) => {
      if (e.target === modal) modal.classList.add("hidden");
    });
  }

  function renderMenu() {
    const v = currentView;
    const body = $("menu-body");
    if (!v) return;
    const me = v.seats.find((s) => s.is_you);
    let html = `
      <form id="rename-form" class="row-form">
        <input id="rename-input" type="text" maxlength="16" value="${escapeHtml(displayName)}" aria-label="Your name" />
        <button class="btn btn-secondary" type="submit">Rename</button>
      </form>`;
    if (me && me.away) html += `<button id="menu-back-btn" class="btn btn-gold" type="button">I'm back</button>`;
    else if (v.phase !== "lobby") html += `<button id="menu-away-btn" class="btn btn-secondary" type="button">Sit out (auto check/fold)</button>`;
    if (v.is_host) {
      if (v.phase === "betting" || v.phase === "hand_complete") {
        html += `<button id="menu-finish-btn" class="btn btn-gold" type="button">End game &amp; show stats</button>`;
      }
      if (v.phase !== "lobby") html += `<button id="menu-end-btn" class="btn btn-danger" type="button">End game (back to players, no stats)</button>`;
    } else {
      html += `<button id="menu-leave-btn" class="btn btn-danger" type="button">Leave table</button>`;
    }
    body.innerHTML = html;
    $("rename-form").addEventListener("submit", (e) => {
      e.preventDefault();
      const name = $("rename-input").value.trim();
      if (!name) return;
      displayName = name;
      localStorage.setItem("holdem_name", name);
      sendCmd({ type: "update_name", display_name: name });
      updateHeader();
      $("menu-modal").classList.add("hidden");
    });
    $("menu-back-btn")?.addEventListener("click", () => {
      sendCmd({ type: "set_away", away: false });
      $("menu-modal").classList.add("hidden");
    });
    $("menu-away-btn")?.addEventListener("click", () => {
      sendCmd({ type: "set_away", away: true });
      $("menu-modal").classList.add("hidden");
    });
    $("menu-finish-btn")?.addEventListener("click", () => {
      const midHand = v.phase === "betting";
      if (window.confirm(midHand ? "End the game now? The current hand is cancelled and bets are returned." : "End the game and show the final stats?")) {
        sendCmd({ type: "end_game" });
        $("menu-modal").classList.add("hidden");
      }
    });
    $("menu-end-btn")?.addEventListener("click", quitToPlayers);
    $("menu-leave-btn")?.addEventListener("click", () => {
      if (window.confirm("Leave this table?")) {
        sendCmd({ type: "leave" });
        $("menu-modal").classList.add("hidden");
      }
    });
  }

  function renderLog() {
    const list = $("log-list");
    if (!currentView) {
      list.innerHTML = "";
      return;
    }
    list.innerHTML = currentView.log
      .slice()
      .reverse()
      .map((l) => `<li>${escapeHtml(l)}</li>`)
      .join("");
  }

  // ---------------------------------------------------------------------------
  // Rendering
  // ---------------------------------------------------------------------------
  const SUITS = { s: "♠", h: "♥", d: "♦", c: "♣" };

  function cardHtml(code, extra = "") {
    if (!code) return `<div class="pcard back ${extra}"></div>`;
    const r = code[0] === "T" ? "10" : code[0];
    const s = code[1];
    const red = s === "h" || s === "d" ? "red" : "black";
    return `<div class="pcard ${red} ${extra}"><span class="r">${r}</span><span class="s">${SUITS[s]}</span></div>`;
  }

  function chips(n) {
    return Number(n).toLocaleString();
  }

  function render() {
    if (!currentView) return;
    const v = currentView;
    if (v.phase === "lobby") renderLobby(v);
    else if (v.phase === "game_over" && v.game_stats) renderGameStats(v);
    else renderTable(v);
    if (!$("log-panel").classList.contains("hidden")) renderLog();
  }

  function renderRoomGate() {
    mainStage.innerHTML = `
      <div class="card gate-card">
        <h1 class="gate-title">Texas Hold'em</h1>
        <p class="muted">No-limit poker for 2 to 9 friends, right in the browser. No accounts, no server.</p>
        <label class="field">
          <span>Your name</span>
          <input id="gate-name" type="text" maxlength="16" value="${escapeHtml(displayName)}" autocomplete="nickname" />
        </label>
        <div class="gate-grid">
          <div class="gate-box">
            <h3>Host a table</h3>
            <p class="muted">Get a 4-character table code to share.</p>
            <button id="create-room-btn" class="btn btn-gold" type="button">Create table</button>
          </div>
          <form id="join-room-form" class="gate-box">
            <h3>Join a table</h3>
            <input id="room-code-input" class="code-input" type="text" maxlength="4" placeholder="ABCD" autocomplete="off" />
            <div class="btn-row">
              <button type="submit" class="btn btn-green">Join</button>
              <button id="watch-btn" type="button" class="btn btn-secondary">Watch</button>
            </div>
          </form>
        </div>
      </div>`;

    const takeName = () => {
      const name = $("gate-name").value.trim();
      if (!name) {
        showToast("Please enter your name.");
        return false;
      }
      displayName = name.slice(0, 16);
      localStorage.setItem("holdem_name", displayName);
      return true;
    };
    const readCode = () => {
      const code = $("room-code-input").value.toUpperCase().replace(/[^A-Z0-9]/g, "");
      if (code.length !== 4) {
        showToast("Enter the 4-character table code.");
        return null;
      }
      return code;
    };
    $("create-room-btn").addEventListener("click", () => {
      if (takeName()) startAsHost(generateRoomCode());
    });
    $("join-room-form").addEventListener("submit", (e) => {
      e.preventDefault();
      const code = readCode();
      if (code && takeName()) joinAsGuest(code, false);
    });
    $("watch-btn").addEventListener("click", () => {
      const code = readCode();
      if (code) joinAsGuest(code, true);
    });
  }

  function renderLobby(v) {
    const s = v.settings;
    const rows = v.seats
      .map(
        (p) => `
        <li class="lobby-player">
          <span class="dot ${p.connected ? "on" : "off"}"></span>
          <span class="lp-name">${escapeHtml(p.name)}${p.is_you ? " (you)" : ""}</span>
          ${p.is_host ? `<span class="tag">Host</span>` : ""}
          ${v.is_host && !p.is_you ? `<button class="btn btn-ghost btn-sm kick-btn" data-id="${escapeHtml(p.id)}" type="button">Remove</button>` : ""}
        </li>`
      )
      .join("");

    const settingsHtml = v.is_host
      ? `
      <form id="settings-form" class="settings-grid">
        <label class="field"><span>Starting stack</span><input name="starting_stack" type="number" min="20" step="10" value="${s.starting_stack}" /></label>
        <label class="field"><span>Small blind</span><input name="small_blind" type="number" min="1" value="${s.small_blind}" /></label>
        <label class="field"><span>Big blind</span><input name="big_blind" type="number" min="1" value="${s.big_blind}" /></label>
        <label class="field"><span>Turn timer (sec, 0 = off)</span><input name="turn_seconds" type="number" min="0" max="300" value="${s.turn_seconds}" /></label>
        <label class="check"><input name="allow_rebuy" type="checkbox" ${s.allow_rebuy ? "checked" : ""} /> Allow rebuys</label>
        <button class="btn btn-secondary" type="submit">Save settings</button>
      </form>`
      : `
      <dl class="settings-read">
        <div><dt>Starting stack</dt><dd>${chips(s.starting_stack)}</dd></div>
        <div><dt>Blinds</dt><dd>${chips(s.small_blind)} / ${chips(s.big_blind)}</dd></div>
        <div><dt>Turn timer</dt><dd>${s.turn_seconds ? `${s.turn_seconds}s` : "Off"}</dd></div>
        <div><dt>Rebuys</dt><dd>${s.allow_rebuy ? "On" : "Off"}</dd></div>
      </dl>`;

    const enough = v.seats.length >= 2;
    mainStage.innerHTML = `
      <div class="lobby">
        <div class="card">
          <h2>Table ${escapeHtml(v.room_code)}</h2>
          <p class="muted">Share this link with friends (up to 9 players):</p>
          <div class="invite-row">
            <input id="invite-input" type="text" readonly value="${escapeHtml(inviteUrl())}" />
            <button id="invite-copy" class="btn btn-secondary" type="button">Copy</button>
          </div>
          <h3>Players (${v.seats.length}/9)</h3>
          <ul class="lobby-list">${rows}</ul>
          ${
            v.is_host
              ? `<button id="start-btn" class="btn btn-gold btn-lg" type="button" ${enough ? "" : "disabled"}>${enough ? "Start game" : "Waiting for players..."}</button>`
              : `<p class="muted waiting">Waiting for the host to start the game...</p>`
          }
        </div>
        <div class="card">
          <h3>Table settings</h3>
          ${settingsHtml}
        </div>
      </div>`;

    $("invite-copy").addEventListener("click", () => {
      navigator.clipboard?.writeText(inviteUrl());
      showToast("Invite link copied.");
    });
    $("start-btn")?.addEventListener("click", () => sendCmd({ type: "start_game" }));
    for (const btn of mainStage.querySelectorAll(".kick-btn")) {
      btn.addEventListener("click", () => sendCmd({ type: "kick_player", target_id: btn.dataset.id }));
    }
    $("settings-form")?.addEventListener("submit", (e) => {
      e.preventDefault();
      const f = e.target;
      sendCmd({
        type: "update_settings",
        settings: {
          starting_stack: Number(f.starting_stack.value),
          small_blind: Number(f.small_blind.value),
          big_blind: Number(f.big_blind.value),
          turn_seconds: Number(f.turn_seconds.value),
          allow_rebuy: f.allow_rebuy.checked,
        },
      });
      showToast("Settings saved.");
    });
  }

  function seatPositions(n) {
    // Points around an ellipse, starting at the bottom (where "you" sit), clockwise.
    const out = [];
    for (let i = 0; i < n; i++) {
      const a = Math.PI / 2 + (i * 2 * Math.PI) / n;
      out.push({ x: 50 + 44 * Math.cos(a), y: 50 + 42 * Math.sin(a) });
    }
    return out;
  }

  function renderTable(v) {
    const seats = v.seats;
    const youIdx = Math.max(0, seats.findIndex((s) => s.is_you));
    const ordered = seats.map((_, k) => seats[(youIdx + k) % seats.length]);
    const pos = seatPositions(ordered.length);
    const result = v.last_result;
    const winners = new Set();
    if (v.phase === "hand_complete" && result) for (const p of result.pots) for (const w of p.winners) winners.add(w);
    const shownHands = new Map((result ? result.shown : []).map((h) => [h.player_id, h]));

    const seatHtml = ordered
      .map((p, k) => {
        const { x, y } = pos[k];
        const cls = [
          "seat",
          p.is_turn ? "turn" : "",
          p.folded ? "folded" : "",
          p.busted ? "busted" : "",
          winners.has(p.id) ? "winner" : "",
          p.is_you ? "you" : "",
          p.connected ? "" : "offline",
        ].join(" ");
        let cardsHtml = "";
        if (p.cards.length) cardsHtml = p.cards.map((c) => cardHtml(c, "sm")).join("");
        else if (p.has_cards) cardsHtml = cardHtml(null, "sm") + cardHtml(null, "sm");
        const status = p.busted
          ? "Out"
          : p.away
          ? "Sitting out"
          : p.all_in
          ? "All-in"
          : p.last_action || (p.in_hand ? "" : v.phase === "betting" ? "Next hand" : "");
        const shown = shownHands.get(p.id);
        const betX = 50 + (x - 50) * 0.62;
        const betY = 50 + (y - 50) * 0.55;
        return `
          <div class="${cls}" style="left:${x}%;top:${y}%">
            <div class="seat-cards">${cardsHtml}</div>
            <div class="seat-plate">
              <div class="seat-name">${escapeHtml(p.name)}</div>
              <div class="seat-chips">${chips(p.chips)}</div>
              ${p.is_turn ? `<div class="timer"><div class="timer-bar" data-timer></div></div>` : ""}
            </div>
            <div class="seat-status">${escapeHtml(shown && v.phase === "hand_complete" ? shown.hand : status)}</div>
            ${p.last_delta ? `<div class="delta ${p.last_delta > 0 ? "pos" : "neg"}">${p.last_delta > 0 ? "+" : "\u2212"}${chips(Math.abs(p.last_delta))}</div>` : ""}
            ${p.is_dealer ? `<div class="dealer-btn">D</div>` : ""}
          </div>
          ${p.bet > 0 ? `<div class="bet-chip" style="left:${betX}%;top:${betY}%"><span class="chip-icon"></span>${chips(p.bet)}</div>` : ""}`;
      })
      .join("");

    const board = [];
    for (let i = 0; i < 5; i++) board.push(v.community[i] ? cardHtml(v.community[i], "board") : `<div class="pcard slot"></div>`);

    let centerInfo = "";
    if (v.phase === "betting") {
      centerInfo = `<div class="pot">Pot ${chips(v.total_pot)}</div>`;
    } else if (v.phase === "hand_complete" && result) {
      centerInfo = `<div class="result">${escapeHtml(result.summary)}</div>`;
    } else if (v.phase === "game_over") {
      const w = seats.find((s) => s.id === v.winner_id);
      centerInfo = `<div class="result big">${w ? `${escapeHtml(w.name)} wins the game!` : "Game over"}</div>`;
    }

    mainStage.innerHTML = `
      <div class="table-wrap">
        <div class="felt">
          <div class="felt-inner">
            <div class="hand-no">${v.hand_number ? `Hand #${v.hand_number}` : ""} · Blinds ${chips(v.settings.small_blind)}/${chips(v.settings.big_blind)}</div>
            <div class="board">${board.join("")}</div>
            ${centerInfo}
          </div>
          ${seatHtml}
        </div>
      </div>
      <div id="action-area" class="action-area">${actionAreaHtml(v)}</div>`;

    wireActions(v);
    updateTimers();
  }

  function actionAreaHtml(v) {
    if (isSpectator) return `<div class="action-msg muted">Spectating table ${escapeHtml(v.room_code)}</div>`;
    const me = v.seats.find((s) => s.is_you);
    const yourHand = v.your_hand ? `<div class="your-hand">${escapeHtml(v.your_hand)}</div>` : "";

    if (v.phase === "game_over") {
      return v.is_host
        ? `<div class="action-msg">${yourHand}<button id="new-game-btn" class="btn btn-gold btn-lg" type="button">New game</button></div>`
        : `<div class="action-msg muted">Waiting for the host to start a new game.</div>`;
    }

    let extra = "";
    if (v.can_rebuy) extra += `<button id="rebuy-btn" class="btn btn-gold" type="button">Rebuy ${chips(v.settings.starting_stack)}</button>`;
    if (me && me.away) extra += `<button id="back-btn" class="btn btn-gold" type="button">I'm back</button>`;

    if (v.phase === "hand_complete") {
      const deal = v.is_host
        ? `<button id="deal-btn" class="btn btn-gold" type="button">Next hand</button>`
        : `<span class="muted">Waiting for the host to deal the next hand.</span>`;
      return `<div class="action-msg">${yourHand}${extra}${deal}</div>`;
    }

    const t = v.your_turn;
    if (!t) {
      const cur = v.seats.find((s) => s.is_turn);
      return `<div class="action-msg">${yourHand}${extra}<span class="muted">${cur ? `Waiting for ${escapeHtml(cur.name)}...` : ""}</span></div>`;
    }

    const min = t.min_raise_to;
    const max = t.max_raise_to;
    if (raiseValue == null || raiseValue < min || raiseValue > max) raiseValue = min;
    const isOpen = v.current_bet === 0;
    const raiseLabel = isOpen ? "Bet" : "Raise to";
    const myBet = me ? me.bet : 0;
    const potRaise = Math.min(max, Math.max(min, v.current_bet + t.to_call + t.pot));
    const halfPot = Math.min(max, Math.max(min, v.current_bet + Math.floor((t.to_call + t.pot) / 2)));

    return `
      <div class="your-turn-banner">Your turn${yourHand ? ` · ${escapeHtml(v.your_hand)}` : ""}</div>
      <div class="actions">
        <button id="fold-btn" class="btn btn-danger" type="button">Fold</button>
        ${
          t.can_check
            ? `<button id="check-btn" class="btn btn-secondary" type="button">Check</button>`
            : `<button id="call-btn" class="btn btn-green" type="button">${t.to_call >= (me ? me.chips : 0) ? "Call all-in" : "Call"} ${chips(t.to_call)}</button>`
        }
        ${
          t.can_raise
            ? `<div class="raise-box">
                <div class="presets">
                  <button class="btn btn-ghost btn-sm preset" data-v="${min}" type="button">Min</button>
                  <button class="btn btn-ghost btn-sm preset" data-v="${halfPot}" type="button">½ Pot</button>
                  <button class="btn btn-ghost btn-sm preset" data-v="${potRaise}" type="button">Pot</button>
                  <button class="btn btn-ghost btn-sm preset" data-v="${max}" type="button">All-in</button>
                </div>
                <div class="raise-row">
                  <input id="raise-range" type="range" min="${min}" max="${max}" step="1" value="${raiseValue}" />
                  <input id="raise-num" type="number" min="${min}" max="${max}" value="${raiseValue}" />
                </div>
                <button id="raise-btn" class="btn btn-gold" type="button">${raiseLabel} <span id="raise-label">${chips(raiseValue)}</span></button>
              </div>`
            : ""
        }
      </div>
      <div class="muted small">${myBet ? `You have ${chips(myBet)} in this round.` : ""}</div>`;
  }

  function wireActions(v) {
    $("new-game-btn")?.addEventListener("click", () => sendCmd({ type: "reset_game" }));
    $("rebuy-btn")?.addEventListener("click", () => sendCmd({ type: "rebuy" }));
    $("back-btn")?.addEventListener("click", () => sendCmd({ type: "set_away", away: false }));
    $("deal-btn")?.addEventListener("click", () => sendCmd({ type: "next_hand" }));
    $("fold-btn")?.addEventListener("click", () => {
      if (v.your_turn && v.your_turn.can_check && !window.confirm("You can check for free. Fold anyway?")) return;
      sendCmd({ type: "act", action: { kind: "fold" } });
    });
    $("check-btn")?.addEventListener("click", () => sendCmd({ type: "act", action: { kind: "check" } }));
    $("call-btn")?.addEventListener("click", () => sendCmd({ type: "act", action: { kind: "call" } }));

    const range = $("raise-range");
    const num = $("raise-num");
    const label = $("raise-label");
    if (!range) return;
    const t = v.your_turn;
    const setVal = (val) => {
      let n = Math.round(Number(val));
      if (!Number.isFinite(n)) n = t.min_raise_to;
      n = Math.max(t.min_raise_to, Math.min(t.max_raise_to, n));
      raiseValue = n;
      range.value = n;
      num.value = n;
      label.textContent = chips(n) + (n === t.max_raise_to ? " (all-in)" : "");
    };
    setVal(raiseValue);
    range.addEventListener("input", () => setVal(range.value));
    num.addEventListener("change", () => setVal(num.value));
    for (const b of mainStage.querySelectorAll(".preset")) b.addEventListener("click", () => setVal(b.dataset.v));
    $("raise-btn").addEventListener("click", () => {
      if (raiseValue >= t.max_raise_to) sendCmd({ type: "act", action: { kind: "all_in" } });
      else sendCmd({ type: "act", action: { kind: "raise", to: raiseValue } });
    });
  }


  // ---------------------------------------------------------------------------
  // End-of-game stats
  // ---------------------------------------------------------------------------
  // Categorical palette (validated for CVD separation and contrast on the dark felt panel).
  const SERIES = ["#338ced", "#e76624", "#00a888", "#d28e05", "#e24d8b", "#0aac23", "#9887ef", "#eb6263"];
  const OTHER_COLOR = "#8a9a90";
  const seriesColor = (order) => (order < SERIES.length ? SERIES[order] : OTHER_COLOR);

  function fmtSigned(n) {
    if (n === 0) return "0";
    return `${n > 0 ? "+" : "\u2212"}${chips(Math.abs(n))}`;
  }

  function pct(a, b) {
    return b ? `${Math.round((a / b) * 100)}%` : "\u2013";
  }

  function fmtDuration(ms) {
    const m = Math.round(ms / 60000);
    if (!ms || m < 1) return "under a minute";
    if (m < 60) return `${m} min`;
    return `${Math.floor(m / 60)} h ${m % 60} min`;
  }

  function miniCards(cards) {
    return `<span class="mini-cards">${(cards || [])
      .map((c) => {
        const r = c[0] === "T" ? "10" : c[0];
        const red = c[1] === "h" || c[1] === "d";
        return `<span class="mini-card ${red ? "red" : ""}">${r}${SUITS[c[1]]}</span>`;
      })
      .join("")}</span>`;
  }

  function renderGameStats(v) {
    const gs = v.game_stats;
    const rows = gs.players;
    const winner = rows[0];
    const byWins = rows.slice().sort((a, b) => b.hands_won - a.hands_won)[0];
    const meRow = rows.find((r) => r.id === v.you_id);

    const tiles = [];
    tiles.push(`
      <div class="stat-tile">
        <div class="tile-label">Winner</div>
        <div class="tile-value">${escapeHtml(winner ? winner.name : "\u2013")}</div>
        <div class="tile-sub">${winner ? `${chips(winner.chips)} chips (${fmtSigned(winner.net)})` : ""}</div>
      </div>`);
    if (gs.biggest_pot) {
      tiles.push(`
      <div class="stat-tile">
        <div class="tile-label">Biggest pot</div>
        <div class="tile-value">${chips(gs.biggest_pot.amount)}</div>
        <div class="tile-sub">${escapeHtml(gs.biggest_pot.winners.join(" & "))}, hand #${gs.biggest_pot.hand_number}${gs.biggest_pot.hand ? ` \u00b7 ${escapeHtml(gs.biggest_pot.hand)}` : ""}</div>
      </div>`);
    }
    if (gs.best_hand) {
      tiles.push(`
      <div class="stat-tile">
        <div class="tile-label">Best hand shown</div>
        <div class="tile-value small-value">${escapeHtml(gs.best_hand.hand)}</div>
        <div class="tile-sub">${escapeHtml(gs.best_hand.player)}, hand #${gs.best_hand.hand_number} ${miniCards(gs.best_hand.cards)}</div>
      </div>`);
    }
    if (byWins && byWins.hands_won > 0) {
      tiles.push(`
      <div class="stat-tile">
        <div class="tile-label">Most hands won</div>
        <div class="tile-value">${escapeHtml(byWins.name)}</div>
        <div class="tile-sub">${byWins.hands_won} of ${byWins.hands_played} hands (${pct(byWins.hands_won, byWins.hands_played)})</div>
      </div>`);
    }

    const tableRows = rows
      .map(
        (r) => `
        <tr class="${r.id === v.you_id ? "me" : ""}">
          <td class="num">${r.rank}</td>
          <td class="who"><span class="swatch" style="background:${seriesColor(r.order)}"></span>${escapeHtml(r.name)}${r.id === v.you_id ? " (you)" : ""}${r.left ? ` <span class="muted">(left)</span>` : ""}</td>
          <td class="num">${chips(r.chips)}</td>
          <td class="num ${r.net > 0 ? "pos" : r.net < 0 ? "neg" : ""}">${fmtSigned(r.net)}</td>
          <td class="num">${r.hands_won}/${r.hands_played}</td>
          <td class="num">${r.showdowns_won}/${r.showdowns}</td>
          <td class="num">${pct(r.vpip, r.hands_played)}</td>
          <td class="num">${pct(r.pfr, r.hands_played)}</td>
          <td class="num">${chips(r.biggest_pot_won)}</td>
          <td class="num">${chips(r.peak_chips)}</td>
          <td>${r.best_hand ? `${escapeHtml(r.best_hand)} ${miniCards(r.best_hand_cards)}` : `<span class="muted">\u2013</span>`}</td>
          <td class="num">${r.rebuys || ""}</td>
        </tr>`
      )
      .join("");

    const youLine = meRow
      ? `You finished <b>#${meRow.rank}</b> with ${chips(meRow.chips)} chips (${fmtSigned(meRow.net)}), won ${meRow.hands_won} of ${meRow.hands_played} hands.`
      : "";

    mainStage.innerHTML = `
      <div class="stats-page">
        <div class="card stats-hero">
          <div class="trophy">\u{1F3C6}</div>
          <h2>${escapeHtml(winner ? `${winner.name} wins the game!` : "Game over")}</h2>
          <p class="muted">${gs.hands_played} hand${gs.hands_played === 1 ? "" : "s"} played \u00b7 ${fmtDuration(gs.duration_ms)} \u00b7 starting stack ${chips(gs.starting_stack)}</p>
          ${youLine ? `<p>${youLine}</p>` : ""}
        </div>
        <div class="stat-tiles">${tiles.join("")}</div>
        <div class="card">
          <h3>Chip counts by hand</h3>
          <div id="chip-chart" class="chip-chart"></div>
          <div id="chip-legend" class="chart-legend"></div>
        </div>
        <div class="card">
          <h3>Final standings</h3>
          <div class="table-scroll">
            <table class="stats-table">
              <thead>
                <tr>
                  <th class="num">#</th><th>Player</th><th class="num">Chips</th><th class="num">Net</th>
                  <th class="num" title="Hands won / hands played">Won</th>
                  <th class="num" title="Showdowns won / showdowns reached">Showdowns</th>
                  <th class="num" title="Voluntarily put chips in preflop">VPIP</th>
                  <th class="num" title="Raised preflop">PFR</th>
                  <th class="num">Biggest pot</th><th class="num">Peak</th><th>Best hand</th><th class="num">Rebuys</th>
                </tr>
              </thead>
              <tbody>${tableRows}</tbody>
            </table>
          </div>
          <p class="muted small">Net counts rebuys: chips minus the starting stack times (1 + rebuys). VPIP: share of hands where the player called or raised before the flop. PFR: share of hands where they raised before the flop.</p>
        </div>
        <div class="stats-actions">
          ${
            isSpectator
              ? ""
              : v.is_host
              ? `<button id="new-game-btn" class="btn btn-gold btn-lg" type="button">New game</button>`
              : `<p class="muted">Waiting for the host to start a new game.</p>`
          }
        </div>
      </div>`;

    $("new-game-btn")?.addEventListener("click", () => sendCmd({ type: "reset_game" }));
    drawChipChart(gs);
  }

  function drawChipChart(gs) {
    const host = $("chip-chart");
    const legend = $("chip-legend");
    if (!host) return;
    const series = gs.players
      .slice()
      .sort((a, b) => a.order - b.order)
      .map((r) => ({ id: r.id, name: r.name, color: seriesColor(r.order), pts: r.chip_history }));
    const maxHand = Math.max(1, ...series.flatMap((s) => s.pts.map((p) => p.hand)));
    const maxChips = Math.max(gs.starting_stack, ...series.flatMap((s) => s.pts.map((p) => p.chips)));
    if (gs.hands_played < 1) {
      host.innerHTML = `<p class="muted">No hands were played.</p>`;
      return;
    }

    // Size the drawing to the container so text stays 12px on phones too.
    const W = Math.max(300, Math.round(host.clientWidth || 820));
    const H = W < 600 ? 230 : 300;
    const m = { l: 56, r: series.length <= 4 ? 96 : 16, t: 12, b: 32 };
    const x = (h) => m.l + (h / maxHand) * (W - m.l - m.r);
    const y = (c) => m.t + (1 - c / maxChips) * (H - m.t - m.b);

    // "Nice" y ticks.
    const step = (() => {
      const raw = maxChips / 4;
      const mag = Math.pow(10, Math.floor(Math.log10(raw)));
      return [1, 2, 2.5, 5, 10].map((k) => k * mag).find((s) => s >= raw);
    })();
    let grid = "";
    for (let c = 0; c <= maxChips + 1e-9; c += step) {
      grid += `<line x1="${m.l}" x2="${W - m.r}" y1="${y(c)}" y2="${y(c)}" class="grid"/><text x="${m.l - 8}" y="${y(c) + 4}" class="tick" text-anchor="end">${chips(c)}</text>`;
    }
    const xStep = Math.max(1, Math.ceil(maxHand / (W < 600 ? 5 : 10)));
    for (let h = 0; h <= maxHand; h += xStep) {
      grid += `<text x="${x(h)}" y="${H - m.b + 18}" class="tick" text-anchor="middle">${h}</text>`;
    }
    grid += `<line x1="${m.l}" x2="${W - m.r}" y1="${y(gs.starting_stack)}" y2="${y(gs.starting_stack)}" class="ref"/>`;

    const lines = series
      .map((s) => {
        if (!s.pts.length) return "";
        const d = s.pts.map((p, i) => `${i ? "L" : "M"}${x(p.hand).toFixed(1)},${y(p.chips).toFixed(1)}`).join(" ");
        const last = s.pts[s.pts.length - 1];
        return `<path d="${d}" fill="none" stroke="${s.color}" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"/>
          <circle cx="${x(last.hand)}" cy="${y(last.chips)}" r="4" fill="${s.color}" stroke="var(--panel)" stroke-width="2"/>`;
      })
      .join("");

    // Direct end labels (up to 4 players), nudged apart so equal stacks don't overlap.
    let labels = "";
    if (series.length <= 4) {
      const ends = series
        .filter((s) => s.pts.length)
        .map((s) => {
          const last = s.pts[s.pts.length - 1];
          return { name: s.name, x: x(last.hand) + 8, y: y(last.chips) + 4 };
        })
        .sort((a, b) => a.y - b.y);
      for (let i = 1; i < ends.length; i++) ends[i].y = Math.max(ends[i].y, ends[i - 1].y + 15);
      const overflow = ends.length ? ends[ends.length - 1].y - (H - m.b + 4) : 0;
      if (overflow > 0) for (const e of ends) e.y -= overflow;
      labels = ends.map((e) => `<text x="${e.x}" y="${e.y}" class="end-label">${escapeHtml(e.name)}</text>`).join("");
    }

    host.innerHTML = `
      <svg viewBox="0 0 ${W} ${H}" class="chart-svg" role="img" aria-label="Chip count of each player after every hand">
        ${grid}
        ${lines}
        ${labels}
        <line id="chart-cross" class="crosshair hidden" y1="${m.t}" y2="${H - m.b}"/>
        <g id="chart-dots"></g>
        <rect id="chart-hit" x="${m.l}" y="${m.t}" width="${W - m.l - m.r}" height="${H - m.t - m.b}" fill="transparent"/>
        <text x="${(W + m.l - m.r) / 2}" y="${H - 2}" class="tick" text-anchor="middle">Hand</text>
      </svg>
      <div id="chart-tip" class="chart-tip hidden"></div>`;

    legend.innerHTML =
      series.length >= 2
        ? series.map((s) => `<span class="legend-item"><span class="swatch" style="background:${s.color}"></span>${escapeHtml(s.name)}</span>`).join("") +
          `<span class="legend-item"><span class="ref-swatch"></span>Starting stack</span>`
        : "";

    // Crosshair + tooltip: chip counts of every player after the hovered hand.
    const svg = host.querySelector("svg");
    const hit = $("chart-hit");
    const cross = $("chart-cross");
    const dots = $("chart-dots");
    const tip = $("chart-tip");
    const valueAt = (s, h) => {
      let v = null;
      for (const p of s.pts) if (p.hand <= h) v = p.chips;
      return v;
    };
    const move = (ev) => {
      const pt = svg.createSVGPoint();
      const src = ev.touches ? ev.touches[0] : ev;
      pt.x = src.clientX;
      pt.y = src.clientY;
      const loc = pt.matrixTransform(svg.getScreenCTM().inverse());
      const h = Math.max(0, Math.min(maxHand, Math.round(((loc.x - m.l) / (W - m.l - m.r)) * maxHand)));
      cross.setAttribute("x1", x(h));
      cross.setAttribute("x2", x(h));
      cross.classList.remove("hidden");
      const vals = series.map((s) => ({ s, v: valueAt(s, h) })).filter((o) => o.v != null).sort((a, b) => b.v - a.v);
      dots.innerHTML = vals.map((o) => `<circle cx="${x(h)}" cy="${y(o.v)}" r="5" fill="${o.s.color}" stroke="var(--panel)" stroke-width="2"/>`).join("");
      tip.innerHTML =
        `<div class="tip-head">${h === 0 ? "Start" : `After hand ${h}`}</div>` +
        vals.map((o) => `<div class="tip-row"><span class="swatch" style="background:${o.s.color}"></span><span class="tip-name">${escapeHtml(o.s.name)}</span><span class="tip-val">${chips(o.v)}</span></div>`).join("");
      tip.classList.remove("hidden");
      const box = host.getBoundingClientRect();
      const px = ((x(h) / W) * box.width);
      tip.style.left = `${px > box.width / 2 ? px - tip.offsetWidth - 12 : px + 12}px`;
      tip.style.top = "8px";
    };
    const leave = () => {
      cross.classList.add("hidden");
      dots.innerHTML = "";
      tip.classList.add("hidden");
    };
    hit.addEventListener("mousemove", move);
    hit.addEventListener("touchmove", move, { passive: true });
    hit.addEventListener("mouseleave", leave);
    hit.addEventListener("touchend", leave);
  }

  // Animate turn timers and the auto-deal countdown without re-rendering.
  function updateTimers() {
    const v = currentView;
    if (!v) return;
    const bar = mainStage.querySelector("[data-timer]");
    if (bar) {
      if (v.turn_deadline_ms && v.settings.turn_seconds) {
        const hostNow = Date.now() - clockOffset;
        const left = Math.max(0, v.turn_deadline_ms - hostNow);
        const frac = Math.min(1, left / (v.settings.turn_seconds * 1000));
        bar.style.width = `${frac * 100}%`;
        bar.classList.toggle("low", frac < 0.3);
      } else {
        bar.parentElement.classList.add("hidden");
      }
    }
  }
  setInterval(updateTimers, 250);

  // Keyboard shortcuts on your turn: F fold, C check/call, R raise.
  document.addEventListener("keydown", (e) => {
    if (!currentView || !currentView.your_turn) return;
    if (e.target && (e.target.tagName === "INPUT" || e.target.tagName === "TEXTAREA")) return;
    const k = e.key.toLowerCase();
    if (k === "f") $("fold-btn")?.click();
    else if (k === "c" || k === "k") ($("check-btn") || $("call-btn"))?.click();
    else if (k === "r") $("raise-btn")?.click();
  });

  // ---------------------------------------------------------------------------
  // Boot
  // ---------------------------------------------------------------------------
  if (roomCode) {
    const savedSnapshot = !isSpectator ? loadHostSnapshot(roomCode) : null;
    if (savedSnapshot) startAsHost(roomCode, savedSnapshot);
    else joinAsGuest(roomCode, isSpectator);
  } else {
    renderRoomGate();
  }
})();
