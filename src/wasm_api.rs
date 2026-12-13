//! Raw `extern "C"` WebAssembly bridge (no wasm-bindgen).
//!
//! Strings go in through `wasm_alloc` + pointer/length pairs; results come back
//! through `wasm_out_ptr` / `wasm_out_len`. Functions return 0 on success and
//! -1 on error (the output buffer then holds the error message).

use crate::game::{Action, GameEngine, Settings};
use serde::Deserialize;
use std::cell::RefCell;
use std::slice;

thread_local! {
    static ENGINE: RefCell<Option<GameEngine>> = const { RefCell::new(None) };
    static LAST_OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WasmCommand {
    Join { player_id: String, display_name: String },
    SetConnected { player_id: String, connected: bool },
    UpdateName { display_name: String },
    UpdateSettings { settings: Settings },
    KickPlayer { target_id: String },
    Leave,
    StartGame,
    Act { action: Action },
    CheckTimeout,
    NextHand,
    Rebuy,
    SetAway { away: bool },
    EndGame,
    ResetGame,
}

#[no_mangle]
pub extern "C" fn wasm_alloc(len: usize) -> *mut u8 {
    let mut buf = Vec::with_capacity(len);
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

/// # Safety
/// `ptr`/`len` must come from `wasm_alloc`.
#[no_mangle]
pub unsafe extern "C" fn wasm_dealloc(ptr: *mut u8, len: usize) {
    if !ptr.is_null() && len > 0 {
        let _ = Vec::from_raw_parts(ptr, 0, len);
    }
}

#[no_mangle]
pub extern "C" fn wasm_out_ptr() -> *const u8 {
    LAST_OUT.with(|o| o.borrow().as_ptr())
}

#[no_mangle]
pub extern "C" fn wasm_out_len() -> usize {
    LAST_OUT.with(|o| o.borrow().len())
}

fn set_out(s: String) -> i32 {
    LAST_OUT.with(|o| *o.borrow_mut() = s.into_bytes());
    0
}

fn set_err(s: String) -> i32 {
    LAST_OUT.with(|o| *o.borrow_mut() = s.into_bytes());
    -1
}

unsafe fn read_str(ptr: *const u8, len: usize) -> String {
    String::from_utf8_lossy(slice::from_raw_parts(ptr, len)).into_owned()
}

fn with_engine<F: FnOnce(&mut GameEngine) -> i32>(f: F) -> i32 {
    ENGINE.with(|e| match e.borrow_mut().as_mut() {
        Some(engine) => f(engine),
        None => set_err("Game engine not initialized.".to_string()),
    })
}

fn json_out<T: serde::Serialize>(value: &T) -> i32 {
    match serde_json::to_string(value) {
        Ok(json) => set_out(json),
        Err(err) => set_err(format!("Serialization error: {err}")),
    }
}

/// # Safety
/// `room_ptr`/`room_len` must describe a valid UTF-8 buffer in wasm memory.
#[no_mangle]
pub unsafe extern "C" fn wasm_init_room(room_ptr: *const u8, room_len: usize, seed: u64) -> i32 {
    let room_code = read_str(room_ptr, room_len);
    ENGINE.with(|e| *e.borrow_mut() = Some(GameEngine::new_with_seed(room_code, seed)));
    set_out("ok".to_string())
}

/// Host wall clock (ms since epoch), used for the turn timer.
#[no_mangle]
pub extern "C" fn wasm_set_clock(now_ms: f64) -> i32 {
    with_engine(|engine| {
        engine.set_clock(now_ms.max(0.0) as u64);
        set_out("ok".to_string())
    })
}

/// # Safety
/// Pointers must describe valid UTF-8 buffers in wasm memory.
#[no_mangle]
pub unsafe extern "C" fn wasm_dispatch(
    player_ptr: *const u8,
    player_len: usize,
    cmd_ptr: *const u8,
    cmd_len: usize,
) -> i32 {
    let player_id = read_str(player_ptr, player_len);
    let cmd_str = read_str(cmd_ptr, cmd_len);
    let cmd: WasmCommand = match serde_json::from_str(&cmd_str) {
        Ok(c) => c,
        Err(err) => return set_err(format!("Invalid command: {err}")),
    };
    with_engine(|engine| {
        let res = match cmd {
            WasmCommand::Join { player_id, display_name } => engine.add_or_reconnect_player(player_id, display_name),
            WasmCommand::SetConnected { player_id, connected } => {
                engine.set_connected(&player_id, connected);
                Ok(())
            }
            WasmCommand::UpdateName { display_name } => engine.update_display_name(&player_id, &display_name),
            WasmCommand::UpdateSettings { settings } => engine.update_settings(&player_id, settings),
            WasmCommand::KickPlayer { target_id } => engine.kick_player(&player_id, &target_id),
            WasmCommand::Leave => engine.leave(&player_id),
            WasmCommand::StartGame => engine.start_game(&player_id),
            WasmCommand::Act { action } => engine.act(&player_id, action),
            WasmCommand::CheckTimeout => engine.check_timeout(&player_id),
            WasmCommand::NextHand => engine.next_hand(&player_id),
            WasmCommand::Rebuy => engine.rebuy(&player_id),
            WasmCommand::SetAway { away } => engine.set_away(&player_id, away),
            WasmCommand::EndGame => engine.end_game(&player_id),
            WasmCommand::ResetGame => engine.reset_game(&player_id),
        };
        match res {
            Ok(()) => {
                engine.bump_version();
                set_out("ok".to_string())
            }
            Err(err) => set_err(err),
        }
    })
}

/// # Safety
/// Pointers must describe a valid UTF-8 buffer in wasm memory.
#[no_mangle]
pub unsafe extern "C" fn wasm_view_for_player(player_ptr: *const u8, player_len: usize) -> i32 {
    let player_id = read_str(player_ptr, player_len);
    with_engine(|engine| match engine.view_for_player(&player_id) {
        Some(view) => json_out(&view),
        None => set_err("Player not found.".to_string()),
    })
}

#[no_mangle]
pub extern "C" fn wasm_view_for_spectator() -> i32 {
    with_engine(|engine| json_out(&engine.view_for_spectator()))
}

#[no_mangle]
pub extern "C" fn wasm_player_ids() -> i32 {
    with_engine(|engine| json_out(&engine.player_ids()))
}

#[no_mangle]
pub extern "C" fn wasm_export_state() -> i32 {
    with_engine(|engine| json_out(&*engine))
}

/// # Safety
/// Pointers must describe a valid UTF-8 buffer in wasm memory.
#[no_mangle]
pub unsafe extern "C" fn wasm_import_state(state_ptr: *const u8, state_len: usize) -> i32 {
    let state_str = read_str(state_ptr, state_len);
    match serde_json::from_str::<GameEngine>(&state_str) {
        Ok(engine) => {
            ENGINE.with(|e| *e.borrow_mut() = Some(engine));
            set_out("ok".to_string())
        }
        Err(err) => set_err(format!("Failed to restore state: {err}")),
    }
}
