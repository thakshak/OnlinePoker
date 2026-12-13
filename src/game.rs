//! Host-authoritative No-Limit Texas Hold'em engine.
//!
//! The host's browser runs this engine (compiled to WebAssembly). Every guest
//! command is applied here, then the host sends each player a private
//! [`PlayerView`] that only contains the hole cards that player may see.

use crate::eval::{self, Card};
use serde::{Deserialize, Serialize};

pub const MAX_PLAYERS: usize = 9;
pub const MIN_PLAYERS: usize = 2;
const MAX_LOG: usize = 40;
const MAX_NAME_LEN: usize = 16;

// ---------------------------------------------------------------------------
// RNG
// ---------------------------------------------------------------------------

/// SplitMix64: small, fast and good enough for shuffling (seeded from `crypto.getRandomValues`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SimpleRng {
    state: u64,
}

impl SimpleRng {
    pub fn new(seed: u64) -> Self {
        Self { state: seed ^ 0x9E37_79B9_7F4A_7C15 }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (rejection sampling, no modulo bias).
    pub fn below(&mut self, n: u64) -> u64 {
        let zone = u64::MAX - (u64::MAX % n);
        loop {
            let v = self.next_u64();
            if v < zone {
                return v % n;
            }
        }
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i as u64 + 1) as usize;
            items.swap(i, j);
        }
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Lobby,
    Betting,
    HandComplete,
    GameOver,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Street {
    Preflop,
    Flop,
    Turn,
    River,
    Showdown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub starting_stack: u64,
    pub small_blind: u64,
    pub big_blind: u64,
    /// Seconds a player has to act; 0 disables the turn timer.
    pub turn_seconds: u64,
    pub allow_rebuy: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            starting_stack: 1000,
            small_blind: 5,
            big_blind: 10,
            turn_seconds: 30,
            allow_rebuy: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    Fold,
    Check,
    Call,
    /// Raise (or bet) so this player's total bet on the current street becomes `to`.
    Raise { to: u64 },
    AllIn,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Player {
    pub id: String,
    pub name: String,
    pub chips: u64,
    pub connected: bool,
    /// Dealt into the current hand.
    pub dealt_in: bool,
    pub folded: bool,
    pub all_in: bool,
    /// Chips put in on the current street.
    pub bet: u64,
    /// Chips put in over the whole hand.
    pub committed: u64,
    pub acted: bool,
    pub can_reraise: bool,
    pub hole: Vec<Card>,
    /// Timed out; acts automatically (check/fold) until they act again.
    pub away: bool,
    /// Left mid-hand; removed when the hand ends.
    pub left: bool,
    /// Cards revealed at showdown.
    pub shown: bool,
    pub last_action: Option<String>,
    pub rebuys: u32,
    /// Chips at the start of the current hand (before blinds).
    #[serde(default)]
    pub start_chips: u64,
    /// Chip change in the last finished hand.
    #[serde(default)]
    pub last_delta: Option<i64>,
    /// Ran out of time this hand; auto-acts for the rest of the hand only.
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    vpip_hand: bool,
    #[serde(default)]
    pfr_hand: bool,
}

impl Player {
    fn new(id: String, name: String, chips: u64) -> Self {
        Self {
            id,
            name,
            chips,
            connected: true,
            dealt_in: false,
            folded: false,
            all_in: false,
            bet: 0,
            committed: 0,
            acted: false,
            can_reraise: true,
            hole: Vec::new(),
            away: false,
            left: false,
            shown: false,
            last_action: None,
            rebuys: 0,
            start_chips: 0,
            last_delta: None,
            timed_out: false,
            vpip_hand: false,
            pfr_hand: false,
        }
    }

    fn active(&self) -> bool {
        self.dealt_in && !self.folded
    }

    fn can_act(&self) -> bool {
        self.active() && !self.all_in
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PotResult {
    pub amount: u64,
    pub winners: Vec<String>,
    pub hand: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShownHand {
    pub player_id: String,
    pub cards: Vec<String>,
    pub best_five: Vec<String>,
    pub hand: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HandResult {
    pub hand_number: u64,
    pub showdown: bool,
    pub pots: Vec<PotResult>,
    pub shown: Vec<ShownHand>,
    pub summary: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChipPoint {
    pub hand: u64,
    pub chips: u64,
}

/// Running per-player stats for the current game. Kept even if the player leaves.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlayerStats {
    pub id: String,
    pub name: String,
    /// Order the player first sat down (stable colour in the chip chart).
    pub order: usize,
    pub hands_played: u32,
    pub hands_won: u32,
    pub showdowns: u32,
    pub showdowns_won: u32,
    /// Hands where the player voluntarily put chips in preflop.
    pub vpip: u32,
    /// Hands where the player raised preflop.
    pub pfr: u32,
    pub folds: u32,
    pub all_ins: u32,
    pub biggest_pot_won: u64,
    pub total_won: u64,
    pub best_hand_score: u32,
    pub best_hand: Option<String>,
    pub best_hand_cards: Vec<String>,
    pub rebuys: u32,
    pub peak_chips: u64,
    pub chips: u64,
    pub left: bool,
    pub chip_history: Vec<ChipPoint>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PotRecord {
    pub amount: u64,
    pub winners: Vec<String>,
    pub hand_number: u64,
    pub hand: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BestHandRecord {
    pub player: String,
    pub hand: String,
    pub cards: Vec<String>,
    pub hand_number: u64,
    score: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatsRow {
    pub rank: usize,
    pub net: i64,
    #[serde(flatten)]
    pub stats: PlayerStats,
}

/// End-of-game summary sent to everyone when the game is over.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GameStats {
    pub hands_played: u64,
    pub duration_ms: u64,
    pub starting_stack: u64,
    pub biggest_pot: Option<PotRecord>,
    pub best_hand: Option<BestHandRecord>,
    pub players: Vec<StatsRow>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GameEngine {
    pub room_code: String,
    pub host_id: Option<String>,
    pub players: Vec<Player>,
    pub settings: Settings,
    pub phase: Phase,
    pub street: Street,
    deck: Vec<Card>,
    pub community: Vec<Card>,
    pub dealer_id: Option<String>,
    pub sb_id: Option<String>,
    pub bb_id: Option<String>,
    pub current_id: Option<String>,
    /// Index of the last player to act (the turn search starts after it).
    cursor: usize,
    pub current_bet: u64,
    pub min_raise: u64,
    pub hand_number: u64,
    pub state_version: u64,
    rng: SimpleRng,
    /// Host wall clock in ms, set by the host before each command.
    pub clock_ms: u64,
    pub turn_started_ms: u64,
    pub last_result: Option<HandResult>,
    pub log: Vec<String>,
    pub winner_id: Option<String>,
    #[serde(default)]
    pub stats: Vec<PlayerStats>,
    #[serde(default)]
    pub biggest_pot: Option<PotRecord>,
    #[serde(default)]
    pub best_hand: Option<BestHandRecord>,
    #[serde(default)]
    pub game_started_ms: u64,
    #[serde(default)]
    pub game_ended_ms: u64,
}

// ---------------------------------------------------------------------------
// Views
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SeatView {
    pub id: String,
    pub name: String,
    pub chips: u64,
    pub bet: u64,
    pub connected: bool,
    pub in_hand: bool,
    pub folded: bool,
    pub all_in: bool,
    pub away: bool,
    pub busted: bool,
    pub is_host: bool,
    pub is_you: bool,
    pub is_dealer: bool,
    pub is_sb: bool,
    pub is_bb: bool,
    pub is_turn: bool,
    pub has_cards: bool,
    /// Visible cards (your own, or revealed at showdown). Empty otherwise.
    pub cards: Vec<String>,
    pub last_action: Option<String>,
    /// Chip change in the hand that just finished (shown between hands).
    pub last_delta: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct YourTurn {
    pub to_call: u64,
    pub can_check: bool,
    pub can_call: bool,
    pub can_raise: bool,
    pub min_raise_to: u64,
    pub max_raise_to: u64,
    pub pot: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlayerView {
    pub state_version: u64,
    pub room_code: String,
    pub phase: Phase,
    pub street: Street,
    pub you_id: Option<String>,
    pub is_host: bool,
    pub host_id: Option<String>,
    pub settings: Settings,
    pub seats: Vec<SeatView>,
    pub community: Vec<String>,
    /// Chips collected from finished streets.
    pub pot: u64,
    /// Pot plus all bets on the current street.
    pub total_pot: u64,
    pub current_bet: u64,
    pub current_player_id: Option<String>,
    pub hand_number: u64,
    pub your_cards: Vec<String>,
    pub your_hand: Option<String>,
    pub your_turn: Option<YourTurn>,
    pub can_rebuy: bool,
    pub turn_deadline_ms: Option<u64>,
    pub server_now_ms: u64,
    pub last_result: Option<HandResult>,
    pub log: Vec<String>,
    pub winner_id: Option<String>,
    /// Only present once the game is over.
    pub game_stats: Option<GameStats>,
}

fn cards_str(cards: &[Card]) -> Vec<String> {
    cards.iter().map(|&c| eval::card_str(c)).collect()
}

fn clean_name(name: &str) -> Result<String, String> {
    let trimmed: String = name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_LEN)
        .collect();
    if trimmed.is_empty() {
        Err("Name cannot be empty.".to_string())
    } else {
        Ok(trimmed)
    }
}

impl GameEngine {
    pub fn new_with_seed(room_code: String, seed: u64) -> Self {
        Self {
            room_code,
            host_id: None,
            players: Vec::new(),
            settings: Settings::default(),
            phase: Phase::Lobby,
            street: Street::Preflop,
            deck: Vec::new(),
            community: Vec::new(),
            dealer_id: None,
            sb_id: None,
            bb_id: None,
            current_id: None,
            cursor: 0,
            current_bet: 0,
            min_raise: 0,
            hand_number: 0,
            state_version: 1,
            rng: SimpleRng::new(seed),
            clock_ms: 0,
            turn_started_ms: 0,
            last_result: None,
            log: Vec::new(),
            winner_id: None,
            stats: Vec::new(),
            biggest_pot: None,
            best_hand: None,
            game_started_ms: 0,
            game_ended_ms: 0,
        }
    }

    // -----------------------------------------------------------------------
    // Stats helpers
    // -----------------------------------------------------------------------

    fn stat_mut(&mut self, id: &str) -> &mut PlayerStats {
        if let Some(i) = self.stats.iter().position(|s| s.id == id) {
            return &mut self.stats[i];
        }
        let (name, chips) = self
            .player(id)
            .map(|p| (p.name.clone(), p.chips))
            .unwrap_or_else(|| ("?".to_string(), 0));
        let order = self.stats.len();
        let first_hand = self.hand_number.saturating_sub(1);
        self.stats.push(PlayerStats {
            id: id.to_string(),
            name,
            order,
            hands_played: 0,
            hands_won: 0,
            showdowns: 0,
            showdowns_won: 0,
            vpip: 0,
            pfr: 0,
            folds: 0,
            all_ins: 0,
            biggest_pot_won: 0,
            total_won: 0,
            best_hand_score: 0,
            best_hand: None,
            best_hand_cards: Vec::new(),
            rebuys: 0,
            peak_chips: chips,
            chips,
            left: false,
            chip_history: vec![ChipPoint { hand: first_hand, chips }],
        });
        self.stats.last_mut().unwrap()
    }

    fn record_pot(&mut self, amount: u64, winners: Vec<String>, hand: Option<String>) {
        if self.biggest_pot.as_ref().map_or(true, |b| amount > b.amount) {
            self.biggest_pot = Some(PotRecord { amount, winners, hand_number: self.hand_number, hand });
        }
    }

    pub fn game_stats(&self) -> GameStats {
        let start = self.settings.starting_stack;
        let mut rows: Vec<PlayerStats> = self.stats.clone();
        for r in &mut rows {
            if let Some(p) = self.player(&r.id) {
                r.name = p.name.clone();
                r.chips = p.chips;
            }
        }
        rows.sort_by(|a, b| a.left.cmp(&b.left).then(b.chips.cmp(&a.chips)));
        let players = rows
            .into_iter()
            .enumerate()
            .map(|(i, s)| StatsRow {
                rank: i + 1,
                net: s.chips as i64 - (start * (1 + s.rebuys as u64)) as i64,
                stats: s,
            })
            .collect();
        GameStats {
            hands_played: self.hand_number,
            duration_ms: self.game_ended_ms.saturating_sub(self.game_started_ms),
            starting_stack: start,
            biggest_pot: self.biggest_pot.clone(),
            best_hand: self.best_hand.clone(),
            players,
        }
    }

    pub fn bump_version(&mut self) {
        self.state_version = self.state_version.wrapping_add(1);
    }

    pub fn set_clock(&mut self, now_ms: u64) {
        self.clock_ms = now_ms;
    }

    pub fn player_ids(&self) -> Vec<String> {
        self.players.iter().map(|p| p.id.clone()).collect()
    }

    fn idx(&self, id: &str) -> Option<usize> {
        self.players.iter().position(|p| p.id == id)
    }

    fn player(&self, id: &str) -> Option<&Player> {
        self.players.iter().find(|p| p.id == id)
    }

    fn is_host(&self, id: &str) -> bool {
        self.host_id.as_deref() == Some(id)
    }

    fn require_host(&self, id: &str) -> Result<(), String> {
        if self.is_host(id) {
            Ok(())
        } else {
            Err("Only the host can do that.".to_string())
        }
    }

    fn push_log(&mut self, line: String) {
        self.log.push(line);
        if self.log.len() > MAX_LOG {
            let excess = self.log.len() - MAX_LOG;
            self.log.drain(0..excess);
        }
    }

    fn name_of(&self, id: &str) -> String {
        self.player(id).map(|p| p.name.clone()).unwrap_or_else(|| "?".to_string())
    }

    // -----------------------------------------------------------------------
    // Lobby / seating
    // -----------------------------------------------------------------------

    pub fn add_or_reconnect_player(&mut self, player_id: String, display_name: String) -> Result<(), String> {
        if player_id.trim().is_empty() {
            return Err("Missing player id.".to_string());
        }
        let name = clean_name(&display_name)?;
        if let Some(i) = self.idx(&player_id) {
            let p = &mut self.players[i];
            p.connected = true;
            if p.left {
                p.left = false;
            }
            return Ok(());
        }
        let seated = self.players.iter().filter(|p| !p.left).count();
        if seated >= MAX_PLAYERS {
            return Err(format!("The table is full ({MAX_PLAYERS} players)."));
        }
        if self.phase == Phase::GameOver {
            return Err("This game has finished. Ask the host to start a new one.".to_string());
        }
        let chips = self.settings.starting_stack;
        self.players.push(Player::new(player_id.clone(), name.clone(), chips));
        if self.host_id.is_none() {
            self.host_id = Some(player_id);
        }
        if self.phase != Phase::Lobby {
            self.push_log(format!("{name} sat down and will be dealt in next hand."));
        }
        Ok(())
    }

    pub fn set_connected(&mut self, player_id: &str, connected: bool) {
        if let Some(i) = self.idx(player_id) {
            self.players[i].connected = connected;
        }
    }

    pub fn update_display_name(&mut self, player_id: &str, display_name: &str) -> Result<(), String> {
        let name = clean_name(display_name)?;
        let i = self.idx(player_id).ok_or("Player not found.")?;
        self.players[i].name = name;
        Ok(())
    }

    pub fn update_settings(&mut self, player_id: &str, settings: Settings) -> Result<(), String> {
        self.require_host(player_id)?;
        if self.phase != Phase::Lobby {
            return Err("Settings can only be changed in the lobby.".to_string());
        }
        if settings.small_blind == 0 || settings.big_blind < settings.small_blind {
            return Err("Big blind must be at least the small blind, and blinds must be above zero.".to_string());
        }
        if settings.starting_stack < settings.big_blind * 2 {
            return Err("Starting stack must be at least two big blinds.".to_string());
        }
        if settings.starting_stack > 1_000_000_000 {
            return Err("Starting stack is too large.".to_string());
        }
        if settings.turn_seconds != 0 && !(5..=300).contains(&settings.turn_seconds) {
            return Err("Turn timer must be 0 (off) or between 5 and 300 seconds.".to_string());
        }
        self.settings = settings;
        let stack = self.settings.starting_stack;
        for p in &mut self.players {
            p.chips = stack;
        }
        Ok(())
    }

    pub fn kick_player(&mut self, player_id: &str, target_id: &str) -> Result<(), String> {
        self.require_host(player_id)?;
        if player_id == target_id {
            return Err("The host cannot kick themselves.".to_string());
        }
        if self.idx(target_id).is_none() {
            return Err("Player not found.".to_string());
        }
        let name = self.name_of(target_id);
        self.remove_player(target_id);
        self.push_log(format!("{name} was removed by the host."));
        Ok(())
    }

    pub fn leave(&mut self, player_id: &str) -> Result<(), String> {
        if self.is_host(player_id) {
            return Err("The host cannot leave; use End game instead.".to_string());
        }
        if self.idx(player_id).is_none() {
            return Err("Player not found.".to_string());
        }
        let name = self.name_of(player_id);
        self.remove_player(player_id);
        self.push_log(format!("{name} left the table."));
        Ok(())
    }

    /// Removes a player now, or (mid-hand) folds them and removes them after the hand.
    fn remove_player(&mut self, id: &str) {
        let Some(i) = self.idx(id) else { return };
        if let Some(st) = self.stats.iter_mut().find(|s| s.id == id) {
            st.left = true;
            st.chips = self.players[i].chips;
        }
        if self.phase == Phase::Betting && self.players[i].dealt_in {
            let was_turn = self.current_id.as_deref() == Some(id);
            let p = &mut self.players[i];
            p.left = true;
            p.connected = false;
            if !p.folded {
                p.folded = true;
                p.last_action = Some("Left".to_string());
            }
            if was_turn {
                self.cursor = i;
            }
            self.progress();
        } else {
            self.players.remove(i);
            if self.cursor >= self.players.len() {
                self.cursor = 0;
            }
        }
    }

    pub fn start_game(&mut self, player_id: &str) -> Result<(), String> {
        self.require_host(player_id)?;
        if self.phase != Phase::Lobby {
            return Err("The game has already started.".to_string());
        }
        let n = self.players.iter().filter(|p| !p.left).count();
        if n < MIN_PLAYERS {
            return Err(format!("Need at least {MIN_PLAYERS} players to start."));
        }
        let stack = self.settings.starting_stack;
        for p in &mut self.players {
            p.chips = stack;
            p.rebuys = 0;
        }
        self.hand_number = 0;
        self.dealer_id = None;
        self.last_result = None;
        self.winner_id = None;
        self.log.clear();
        self.stats.clear();
        self.biggest_pot = None;
        self.best_hand = None;
        self.game_started_ms = self.clock_ms;
        self.game_ended_ms = 0;
        let ids: Vec<String> = self.players.iter().filter(|p| !p.left).map(|p| p.id.clone()).collect();
        for id in ids {
            self.stat_mut(&id);
        }
        self.push_log(format!(
            "Game started: {} players, blinds {}/{}, stacks {}.",
            n, self.settings.small_blind, self.settings.big_blind, stack
        ));
        self.start_hand()
    }

    /// Host ends the game and returns everyone to the lobby.
    pub fn reset_game(&mut self, player_id: &str) -> Result<(), String> {
        self.require_host(player_id)?;
        self.players.retain(|p| !p.left);
        let stack = self.settings.starting_stack;
        for p in &mut self.players {
            *p = Player {
                chips: stack,
                connected: p.connected,
                ..Player::new(p.id.clone(), p.name.clone(), stack)
            };
        }
        self.phase = Phase::Lobby;
        self.street = Street::Preflop;
        self.community.clear();
        self.deck.clear();
        self.current_id = None;
        self.dealer_id = None;
        self.sb_id = None;
        self.bb_id = None;
        self.current_bet = 0;
        self.hand_number = 0;
        self.last_result = None;
        self.winner_id = None;
        self.log.clear();
        Ok(())
    }

    pub fn rebuy(&mut self, player_id: &str) -> Result<(), String> {
        if !self.settings.allow_rebuy {
            return Err("Rebuys are turned off for this table.".to_string());
        }
        if !matches!(self.phase, Phase::Betting | Phase::HandComplete) {
            return Err("You can only rebuy during a game.".to_string());
        }
        let i = self.idx(player_id).ok_or("Player not found.")?;
        let p = &mut self.players[i];
        if p.chips > 0 || p.active() {
            return Err("You can only rebuy when you are out of chips.".to_string());
        }
        p.chips = self.settings.starting_stack;
        p.rebuys += 1;
        let name = p.name.clone();
        let id = p.id.clone();
        self.stat_mut(&id).rebuys += 1;
        self.push_log(format!("{name} rebought for {}.", self.settings.starting_stack));
        Ok(())
    }

    pub fn set_away(&mut self, player_id: &str, away: bool) -> Result<(), String> {
        let i = self.idx(player_id).ok_or("Player not found.")?;
        self.players[i].away = away;
        if away && self.phase == Phase::Betting && self.current_id.as_deref() == Some(player_id) {
            self.progress();
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Hand flow
    // -----------------------------------------------------------------------

    fn next_index(&self, from: usize, pred: impl Fn(&Player) -> bool) -> Option<usize> {
        let n = self.players.len();
        (1..=n).map(|k| (from + k) % n).find(|&i| pred(&self.players[i]))
    }

    fn start_hand(&mut self) -> Result<(), String> {
        // Drop players who left during the previous hand, remembering where the button was.
        let old_dealer_idx = self.dealer_id.as_deref().and_then(|d| self.idx(d));
        let next_dealer_id = match old_dealer_idx {
            Some(d) => self
                .next_index(d, |p| p.chips > 0 && !p.left)
                .map(|i| self.players[i].id.clone()),
            None => None,
        };
        self.players.retain(|p| !p.left);

        let eligible: Vec<usize> = (0..self.players.len()).filter(|&i| self.players[i].chips > 0).collect();
        if eligible.len() < MIN_PLAYERS {
            self.finish_game();
            return Ok(());
        }

        let dealer = match next_dealer_id.and_then(|id| self.idx(&id)) {
            Some(i) => i,
            None => eligible[self.rng.below(eligible.len() as u64) as usize],
        };

        self.hand_number += 1;
        self.phase = Phase::Betting;
        self.street = Street::Preflop;
        self.community.clear();
        self.last_result = None;
        let mut deck: Vec<Card> = (0..52).collect();
        self.rng.shuffle(&mut deck);
        self.deck = deck;

        for p in &mut self.players {
            p.dealt_in = p.chips > 0;
            p.folded = false;
            p.all_in = false;
            p.bet = 0;
            p.committed = 0;
            p.acted = false;
            p.can_reraise = true;
            p.hole.clear();
            p.shown = false;
            p.last_action = None;
            p.last_delta = None;
            p.start_chips = p.chips;
            p.vpip_hand = false;
            p.pfr_hand = false;
            // A timeout only covers the hand it happened in; nothing plays itself
            // in the next hand (players can still choose "Sit out").
            p.timed_out = false;
        }
        let dealt: Vec<String> = self.players.iter().filter(|p| p.dealt_in).map(|p| p.id.clone()).collect();
        for id in dealt {
            self.stat_mut(&id).hands_played += 1;
        }

        let heads_up = eligible.len() == 2;
        let sb = if heads_up {
            dealer
        } else {
            self.next_index(dealer, |p| p.dealt_in).unwrap()
        };
        let bb = self.next_index(sb, |p| p.dealt_in).unwrap();
        self.dealer_id = Some(self.players[dealer].id.clone());
        self.sb_id = Some(self.players[sb].id.clone());
        self.bb_id = Some(self.players[bb].id.clone());

        self.push_log(format!(
            "Hand #{}: {} has the button.",
            self.hand_number, self.players[dealer].name
        ));

        let (sb_amt, bb_amt) = (self.settings.small_blind, self.settings.big_blind);
        self.post(sb, sb_amt, "SB");
        self.post(bb, bb_amt, "BB");
        self.current_bet = bb_amt;
        self.min_raise = bb_amt;

        // Deal two cards each, one at a time, starting left of the button.
        for _ in 0..2 {
            let mut i = dealer;
            for _ in 0..self.players.len() {
                i = (i + 1) % self.players.len();
                if self.players[i].dealt_in {
                    let c = self.deck.pop().unwrap();
                    self.players[i].hole.push(c);
                }
            }
        }

        self.cursor = bb;
        self.current_id = None;
        self.progress();
        Ok(())
    }

    fn post(&mut self, i: usize, amount: u64, label: &str) {
        let p = &mut self.players[i];
        let amt = amount.min(p.chips);
        p.chips -= amt;
        p.bet += amt;
        p.committed += amt;
        if p.chips == 0 {
            p.all_in = true;
        }
        p.last_action = Some(format!("{label} {amt}"));
    }

    fn active_count(&self) -> usize {
        self.players.iter().filter(|p| p.active()).count()
    }

    fn needs_action(&self, p: &Player) -> bool {
        p.can_act() && (!p.acted || p.bet < self.current_bet)
    }

    /// Moves the hand forward until someone must act or the hand is over.
    fn progress(&mut self) {
        loop {
            if self.phase != Phase::Betting {
                return;
            }
            if self.active_count() <= 1 {
                self.award_uncontested();
                return;
            }
            let next = self.next_index(self.cursor, |p| self.needs_action(p));
            match next {
                None => {
                    self.end_street();
                    continue;
                }
                Some(i) => {
                    let id = self.players[i].id.clone();
                    if self.current_id.as_deref() != Some(&id) {
                        self.current_id = Some(id);
                        self.turn_started_ms = self.clock_ms;
                    }
                    let p = &self.players[i];
                    if p.away || p.left || p.timed_out {
                        let auto = if p.bet >= self.current_bet { Action::Check } else { Action::Fold };
                        self.apply_action(i, auto, true);
                        continue;
                    }
                    return;
                }
            }
        }
    }

    pub fn act(&mut self, player_id: &str, action: Action) -> Result<(), String> {
        if self.phase != Phase::Betting {
            return Err("There is no hand in progress.".to_string());
        }
        if self.current_id.as_deref() != Some(player_id) {
            return Err("It is not your turn.".to_string());
        }
        let i = self.idx(player_id).ok_or("Player not found.")?;
        self.validate(i, action)?;
        self.players[i].away = false;
        self.players[i].timed_out = false;
        self.apply_action(i, action, false);
        self.progress();
        Ok(())
    }

    /// Host calls this periodically; auto-acts for a player whose turn timer ran out.
    pub fn check_timeout(&mut self, player_id: &str) -> Result<(), String> {
        self.require_host(player_id)?;
        if self.phase != Phase::Betting || self.settings.turn_seconds == 0 {
            return Err("noop".to_string());
        }
        let Some(cur) = self.current_id.clone() else {
            return Err("noop".to_string());
        };
        let deadline = self.turn_started_ms + self.settings.turn_seconds * 1000;
        if self.clock_ms < deadline {
            return Err("noop".to_string());
        }
        let i = self.idx(&cur).ok_or("noop")?;
        let name = self.players[i].name.clone();
        self.players[i].timed_out = true;
        self.push_log(format!("{name} ran out of time."));
        let auto = if self.players[i].bet >= self.current_bet { Action::Check } else { Action::Fold };
        self.apply_action(i, auto, true);
        self.progress();
        Ok(())
    }

    fn raise_limits(&self, i: usize) -> (bool, u64, u64) {
        let p = &self.players[i];
        let max_to = p.bet + p.chips;
        let others_can_act = self
            .players
            .iter()
            .enumerate()
            .any(|(j, q)| j != i && q.can_act());
        let min_to = (self.current_bet + self.min_raise).min(max_to);
        let can = p.can_reraise && others_can_act && max_to > self.current_bet;
        (can, min_to, max_to)
    }

    fn validate(&self, i: usize, action: Action) -> Result<(), String> {
        let p = &self.players[i];
        let to_call = self.current_bet.saturating_sub(p.bet);
        match action {
            Action::Fold | Action::Call | Action::AllIn => Ok(()),
            Action::Check => {
                if to_call > 0 {
                    Err(format!("You cannot check; {to_call} to call."))
                } else {
                    Ok(())
                }
            }
            Action::Raise { to } => {
                let (can, min_to, max_to) = self.raise_limits(i);
                if !can {
                    return Err("You cannot raise right now.".to_string());
                }
                if to > max_to {
                    return Err("You don't have that many chips.".to_string());
                }
                if to < min_to {
                    return Err(format!("Minimum raise is to {min_to}."));
                }
                Ok(())
            }
        }
    }

    fn apply_action(&mut self, i: usize, action: Action, auto: bool) {
        self.cursor = i;
        let to_call = self.current_bet.saturating_sub(self.players[i].bet);
        let name = self.players[i].name.clone();
        let suffix = if auto { " (auto)" } else { "" };
        let action = match action {
            Action::Call if to_call == 0 => Action::Check,
            Action::AllIn => {
                let p = &self.players[i];
                let max_to = p.bet + p.chips;
                if max_to > self.current_bet && self.raise_limits(i).0 {
                    Action::Raise { to: max_to }
                } else {
                    Action::Call
                }
            }
            a => a,
        };
        match action {
            Action::Fold => {
                let p = &mut self.players[i];
                p.folded = true;
                p.last_action = Some("Fold".to_string());
                self.push_log(format!("{name} folds{suffix}."));
            }
            Action::Check => {
                self.players[i].last_action = Some("Check".to_string());
                self.push_log(format!("{name} checks{suffix}."));
            }
            Action::Call => {
                let p = &mut self.players[i];
                let amt = to_call.min(p.chips);
                p.chips -= amt;
                p.bet += amt;
                p.committed += amt;
                if p.chips == 0 {
                    p.all_in = true;
                }
                let label = if p.all_in { format!("All-in {}", p.bet) } else { format!("Call {amt}") };
                p.last_action = Some(label.clone());
                self.push_log(format!("{name}: {label}{suffix}."));
            }
            Action::Raise { to } => {
                let was_open = self.current_bet == 0;
                let p = &mut self.players[i];
                let amt = to - p.bet;
                p.chips -= amt;
                p.bet = to;
                p.committed += amt;
                if p.chips == 0 {
                    p.all_in = true;
                }
                let raise_size = to - self.current_bet;
                let full = raise_size >= self.min_raise;
                let verb = if was_open { "Bet" } else { "Raise to" };
                let label = if p.all_in { format!("All-in {to}") } else { format!("{verb} {to}") };
                p.last_action = Some(label.clone());
                self.current_bet = to;
                if full {
                    self.min_raise = raise_size;
                }
                for (j, q) in self.players.iter_mut().enumerate() {
                    if j == i {
                        continue;
                    }
                    if full {
                        q.can_reraise = true;
                    } else if q.acted {
                        // A short all-in does not reopen the betting for players who already acted.
                        q.can_reraise = false;
                    }
                    q.acted = false;
                }
                self.push_log(format!("{name}: {label}{suffix}."));
            }
            Action::AllIn => unreachable!(),
        }
        let preflop = self.street == Street::Preflop;
        let became_all_in = self.players[i].all_in && !matches!(action, Action::Fold | Action::Check);
        let id = self.players[i].id.clone();
        {
            let p = &mut self.players[i];
            if preflop && !auto {
                match action {
                    Action::Call if to_call > 0 => p.vpip_hand = true,
                    Action::Raise { .. } => {
                        p.vpip_hand = true;
                        p.pfr_hand = true;
                    }
                    _ => {}
                }
            }
        }
        let st = self.stat_mut(&id);
        if action == Action::Fold {
            st.folds += 1;
        }
        if became_all_in {
            st.all_ins += 1;
        }
        self.players[i].acted = true;
        if self.players[i].folded && self.current_id.as_deref() == Some(&self.players[i].id) {
            self.current_id = None;
        }
    }

    fn end_street(&mut self) {
        for p in &mut self.players {
            p.bet = 0;
            p.acted = false;
            p.can_reraise = true;
            if p.active() && !p.all_in {
                p.last_action = None;
            }
        }
        self.current_bet = 0;
        self.min_raise = self.settings.big_blind;
        self.current_id = None;
        let dealer = self.dealer_id.as_deref().and_then(|d| self.idx(d)).unwrap_or(0);
        self.cursor = dealer;

        let next = match self.street {
            Street::Preflop => Street::Flop,
            Street::Flop => Street::Turn,
            Street::Turn => Street::River,
            Street::River | Street::Showdown => Street::Showdown,
        };
        match next {
            Street::Flop => {
                self.deck.pop(); // burn
                for _ in 0..3 {
                    let c = self.deck.pop().unwrap();
                    self.community.push(c);
                }
            }
            Street::Turn | Street::River => {
                self.deck.pop();
                let c = self.deck.pop().unwrap();
                self.community.push(c);
            }
            _ => {}
        }
        self.street = next;
        if next == Street::Showdown {
            self.showdown();
            return;
        }
        let board = cards_str(&self.community).join(" ");
        let label = match next {
            Street::Flop => "Flop",
            Street::Turn => "Turn",
            _ => "River",
        };
        self.push_log(format!("{label}: {board}"));
        // With at most one player able to bet, the loop in `progress` finds nobody
        // needing action and keeps dealing until showdown.
    }

    /// Returns the part of the largest bet nobody matched.
    fn refund_uncalled(&mut self) {
        let mut order: Vec<usize> = (0..self.players.len()).filter(|&i| self.players[i].dealt_in).collect();
        order.sort_by(|&a, &b| self.players[b].committed.cmp(&self.players[a].committed));
        if order.len() < 2 {
            return;
        }
        let top = order[0];
        let second = self.players[order[1]].committed;
        let p = &mut self.players[top];
        if p.committed > second {
            let refund = p.committed - second;
            p.committed -= refund;
            p.chips += refund;
            p.bet = p.bet.saturating_sub(refund);
            if p.chips > 0 {
                p.all_in = false;
            }
        }
    }

    fn award_uncontested(&mut self) {
        self.refund_uncalled();
        let total: u64 = self.players.iter().map(|p| p.committed).sum();
        let Some(w) = self.players.iter().position(|p| p.active()) else {
            return;
        };
        self.players[w].chips += total;
        let name = self.players[w].name.clone();
        let id = self.players[w].id.clone();
        {
            let st = self.stat_mut(&id);
            st.hands_won += 1;
            st.total_won += total;
            st.biggest_pot_won = st.biggest_pot_won.max(total);
        }
        self.record_pot(total, vec![name.clone()], None);
        let summary = format!("{name} wins {total} (everyone else folded).");
        self.push_log(summary.clone());
        self.last_result = Some(HandResult {
            hand_number: self.hand_number,
            showdown: false,
            pots: vec![PotResult { amount: total, winners: vec![id], hand: None }],
            shown: Vec::new(),
            summary,
        });
        self.finish_hand();
    }

    fn showdown(&mut self) {
        self.refund_uncalled();
        let n = self.players.len();
        let scores: Vec<Option<(u32, [Card; 5])>> = self
            .players
            .iter()
            .map(|p| {
                if p.active() {
                    let mut all = p.hole.clone();
                    all.extend_from_slice(&self.community);
                    Some(eval::best_hand(&all))
                } else {
                    None
                }
            })
            .collect();

        // Build main pot and side pots from commitment levels.
        let mut levels: Vec<u64> = self
            .players
            .iter()
            .filter(|p| p.dealt_in && p.committed > 0)
            .map(|p| p.committed)
            .collect();
        levels.sort_unstable();
        levels.dedup();

        let dealer = self.dealer_id.as_deref().and_then(|d| self.idx(d)).unwrap_or(0);
        let mut won = vec![0u64; n];
        let mut pots: Vec<PotResult> = Vec::new();
        let mut prev = 0u64;
        let mut carry = 0u64;
        for level in levels {
            let amount: u64 = self
                .players
                .iter()
                .map(|p| p.committed.min(level).saturating_sub(prev.min(p.committed)))
                .sum::<u64>()
                + carry;
            carry = 0;
            let eligible: Vec<usize> = (0..n)
                .filter(|&i| self.players[i].active() && self.players[i].committed >= level)
                .collect();
            prev = level;
            if eligible.is_empty() {
                carry = amount;
                continue;
            }
            let best = eligible.iter().map(|&i| scores[i].unwrap().0).max().unwrap();
            // Winners ordered from the left of the button (they get odd chips first).
            let mut winners: Vec<usize> = (1..=n)
                .map(|k| (dealer + k) % n)
                .filter(|i| eligible.contains(i) && scores[*i].unwrap().0 == best)
                .collect();
            winners.dedup();
            let share = amount / winners.len() as u64;
            let mut odd = amount % winners.len() as u64;
            for &w in &winners {
                let extra = if odd > 0 {
                    odd -= 1;
                    1
                } else {
                    0
                };
                self.players[w].chips += share + extra;
                won[w] += share + extra;
            }
            let hand = eval::describe(best);
            // Merge with the previous pot when the same players win with the same hand.
            let ids: Vec<String> = winners.iter().map(|&w| self.players[w].id.clone()).collect();
            if let Some(last) = pots.last_mut() {
                if last.winners == ids {
                    last.amount += amount;
                    continue;
                }
            }
            pots.push(PotResult { amount, winners: ids, hand: Some(hand) });
        }
        if carry > 0 {
            // Should not happen after the uncalled-bet refund, but never lose chips.
            if let Some(i) = (0..n).find(|&i| self.players[i].active()) {
                self.players[i].chips += carry;
            }
        }

        // Stats: showdowns, wins, best hands, biggest pot.
        let hand_total: u64 = won.iter().sum();
        let mut top: Option<(u32, usize, [Card; 5])> = None;
        for i in 0..n {
            let Some((score, five)) = scores[i] else { continue };
            if top.map_or(true, |t| score > t.0) {
                top = Some((score, i, five));
            }
            let id = self.players[i].id.clone();
            let cards_used = cards_str(&five);
            let won_i = won[i];
            let st = self.stat_mut(&id);
            st.showdowns += 1;
            if score > st.best_hand_score || st.best_hand.is_none() {
                st.best_hand_score = score;
                st.best_hand = Some(eval::describe(score));
                st.best_hand_cards = cards_used;
            }
            if won_i > 0 {
                st.showdowns_won += 1;
                st.hands_won += 1;
                st.total_won += won_i;
                st.biggest_pot_won = st.biggest_pot_won.max(won_i);
            }
        }
        if let Some((score, i, five)) = top {
            if self.best_hand.as_ref().map_or(true, |b| score > b.score) {
                self.best_hand = Some(BestHandRecord {
                    player: self.players[i].name.clone(),
                    hand: eval::describe(score),
                    cards: cards_str(&five),
                    hand_number: self.hand_number,
                    score,
                });
            }
            let winners: Vec<String> = (0..n).filter(|&j| won[j] > 0).map(|j| self.players[j].name.clone()).collect();
            let best_desc = pots.first().and_then(|p| p.hand.clone());
            self.record_pot(hand_total, winners, best_desc);
        }

        let mut shown = Vec::new();
        for i in 0..n {
            if let Some((score, five)) = scores[i] {
                self.players[i].shown = true;
                shown.push(ShownHand {
                    player_id: self.players[i].id.clone(),
                    cards: cards_str(&self.players[i].hole),
                    best_five: cards_str(&five),
                    hand: eval::describe(score),
                });
            }
        }

        let mut parts = Vec::new();
        for (k, pot) in pots.iter().enumerate() {
            let names: Vec<String> = pot.winners.iter().map(|id| self.name_of(id)).collect();
            let label = if pots.len() == 1 {
                String::new()
            } else if k == 0 {
                " the main pot".to_string()
            } else {
                format!(" side pot {k}")
            };
            let verb = if names.len() > 1 { "split" } else { "wins" };
            parts.push(format!(
                "{} {verb}{label} ({}) with {}",
                names.join(" & "),
                pot.amount,
                pot.hand.clone().unwrap_or_default()
            ));
        }
        let summary = parts.join("; ") + ".";
        self.push_log(summary.clone());
        self.last_result = Some(HandResult {
            hand_number: self.hand_number,
            showdown: true,
            pots,
            shown,
            summary,
        });
        self.finish_hand();
    }

    fn finish_hand(&mut self) {
        self.phase = Phase::HandComplete;
        self.street = Street::Showdown;
        self.current_id = None;
        self.current_bet = 0;
        for p in &mut self.players {
            p.bet = 0;
            p.all_in = false;
        }
        let hand = self.hand_number;
        let snapshot: Vec<(String, u64, bool, bool, bool, i64)> = self
            .players
            .iter()
            .map(|p| (p.id.clone(), p.chips, p.dealt_in, p.vpip_hand, p.pfr_hand, p.chips as i64 - p.start_chips as i64))
            .collect();
        for p in &mut self.players {
            if p.dealt_in {
                p.last_delta = Some(p.chips as i64 - p.start_chips as i64);
            }
        }
        for (id, chips, dealt, vpip, pfr, _) in snapshot {
            let st = self.stat_mut(&id);
            if dealt {
                if vpip {
                    st.vpip += 1;
                }
                if pfr {
                    st.pfr += 1;
                }
            }
            st.chips = chips;
            st.peak_chips = st.peak_chips.max(chips);
            st.chip_history.push(ChipPoint { hand, chips });
        }
        let busted: Vec<String> = self
            .players
            .iter()
            .filter(|p| p.dealt_in && p.chips == 0 && !p.left)
            .map(|p| p.name.clone())
            .collect();
        for name in busted {
            self.push_log(format!("{name} is out of chips."));
        }
    }

    fn finish_game(&mut self) {
        self.phase = Phase::GameOver;
        self.current_id = None;
        self.game_ended_ms = self.clock_ms;
        let chips: Vec<(String, u64)> = self.players.iter().map(|p| (p.id.clone(), p.chips)).collect();
        for (id, c) in chips {
            if self.stats.iter().any(|s| s.id == id) {
                self.stat_mut(&id).chips = c;
            }
        }
        let winner = self.players.iter().filter(|p| p.chips > 0).max_by_key(|p| p.chips);
        self.winner_id = winner.map(|p| p.id.clone());
        if let Some(w) = winner {
            let line = format!("{} wins the game with {} chips!", w.name, w.chips);
            self.push_log(line);
        }
    }

    pub fn next_hand(&mut self, player_id: &str) -> Result<(), String> {
        self.require_host(player_id)?;
        if self.phase != Phase::HandComplete {
            return Err("The current hand is not finished.".to_string());
        }
        self.start_hand()
    }

    /// Host ends the game now and shows the final stats. A hand in progress is
    /// cancelled and everyone gets back what they put in.
    pub fn end_game(&mut self, player_id: &str) -> Result<(), String> {
        self.require_host(player_id)?;
        match self.phase {
            Phase::Betting => {
                for p in &mut self.players {
                    p.chips += p.committed;
                    p.committed = 0;
                    p.bet = 0;
                    p.all_in = false;
                    p.hole.clear();
                }
                self.community.clear();
                let n = self.hand_number;
                self.push_log(format!("Hand #{n} was cancelled; bets returned."));
                // The cancelled hand doesn't count.
                let dealt: Vec<String> = self.players.iter().filter(|p| p.dealt_in).map(|p| p.id.clone()).collect();
                for id in dealt {
                    let st = self.stat_mut(&id);
                    st.hands_played = st.hands_played.saturating_sub(1);
                }
                self.hand_number = self.hand_number.saturating_sub(1);
            }
            Phase::HandComplete => {}
            _ => return Err("There is no game in progress.".to_string()),
        }
        self.players.retain(|p| !p.left);
        self.push_log("The host ended the game.".to_string());
        self.finish_game();
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Views
    // -----------------------------------------------------------------------

    fn build_view(&self, viewer: Option<&str>) -> PlayerView {
        let in_hand_phase = matches!(self.phase, Phase::Betting | Phase::HandComplete);
        let seats = self
            .players
            .iter()
            .map(|p| {
                let is_you = viewer == Some(p.id.as_str());
                let visible = (is_you || p.shown) && in_hand_phase;
                SeatView {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    chips: p.chips,
                    bet: p.bet,
                    connected: p.connected,
                    in_hand: p.dealt_in && in_hand_phase,
                    folded: p.folded,
                    all_in: p.all_in,
                    away: p.away || (p.timed_out && self.phase == Phase::Betting),
                    busted: self.phase != Phase::Lobby && p.chips == 0 && !p.active(),
                    is_host: self.is_host(&p.id),
                    is_you,
                    is_dealer: in_hand_phase && self.dealer_id.as_deref() == Some(&p.id),
                    is_sb: self.phase == Phase::Betting && self.sb_id.as_deref() == Some(&p.id),
                    is_bb: self.phase == Phase::Betting && self.bb_id.as_deref() == Some(&p.id),
                    is_turn: self.current_id.as_deref() == Some(&p.id),
                    has_cards: in_hand_phase && p.dealt_in && !p.folded && !p.hole.is_empty(),
                    cards: if visible { cards_str(&p.hole) } else { Vec::new() },
                    last_action: if in_hand_phase { p.last_action.clone() } else { None },
                    last_delta: if self.phase == Phase::HandComplete { p.last_delta } else { None },
                }
            })
            .collect();

        let bets: u64 = self.players.iter().map(|p| p.bet).sum();
        let committed: u64 = self.players.iter().map(|p| p.committed).sum();
        let pot = if self.phase == Phase::Betting { committed - bets } else { 0 };

        let me = viewer.and_then(|v| self.idx(v));
        let your_cards = match me {
            Some(i) if in_hand_phase => cards_str(&self.players[i].hole),
            _ => Vec::new(),
        };
        let your_hand = match me {
            Some(i) if in_hand_phase && self.players[i].hole.len() == 2 && self.community.len() >= 3 => {
                let mut all = self.players[i].hole.clone();
                all.extend_from_slice(&self.community);
                Some(eval::describe(eval::best_hand(&all).0))
            }
            _ => None,
        };
        let your_turn = match me {
            Some(i) if self.phase == Phase::Betting && self.current_id.as_deref() == viewer => {
                let p = &self.players[i];
                let to_call = self.current_bet.saturating_sub(p.bet);
                let (can_raise, min_to, max_to) = self.raise_limits(i);
                Some(YourTurn {
                    to_call: to_call.min(p.chips),
                    can_check: to_call == 0,
                    can_call: to_call > 0,
                    can_raise,
                    min_raise_to: min_to,
                    max_raise_to: max_to,
                    pot: pot + bets,
                })
            }
            _ => None,
        };
        let can_rebuy = match me {
            Some(i) => {
                let p = &self.players[i];
                self.settings.allow_rebuy
                    && matches!(self.phase, Phase::Betting | Phase::HandComplete)
                    && p.chips == 0
                    && !p.active()
            }
            None => false,
        };
        let turn_deadline_ms = if self.phase == Phase::Betting && self.settings.turn_seconds > 0 && self.current_id.is_some() {
            Some(self.turn_started_ms + self.settings.turn_seconds * 1000)
        } else {
            None
        };

        PlayerView {
            state_version: self.state_version,
            room_code: self.room_code.clone(),
            phase: self.phase,
            street: self.street,
            you_id: viewer.map(|v| v.to_string()),
            is_host: viewer.map(|v| self.is_host(v)).unwrap_or(false),
            host_id: self.host_id.clone(),
            settings: self.settings.clone(),
            seats,
            community: cards_str(&self.community),
            pot,
            total_pot: pot + bets,
            current_bet: self.current_bet,
            current_player_id: self.current_id.clone(),
            hand_number: self.hand_number,
            your_cards,
            your_hand,
            your_turn,
            can_rebuy,
            turn_deadline_ms,
            server_now_ms: self.clock_ms,
            last_result: self.last_result.clone(),
            log: self.log.clone(),
            winner_id: self.winner_id.clone(),
            game_stats: if self.phase == Phase::GameOver { Some(self.game_stats()) } else { None },
        }
    }

    pub fn view_for_player(&self, viewer_id: &str) -> Option<PlayerView> {
        self.idx(viewer_id)?;
        Some(self.build_view(Some(viewer_id)))
    }

    pub fn view_for_spectator(&self) -> PlayerView {
        self.build_view(None)
    }

    /// Total chips on the table (stacks plus everything committed this hand).
    pub fn total_chips(&self) -> u64 {
        self.players.iter().map(|p| p.chips + if self.phase == Phase::Betting { p.committed } else { 0 }).sum()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::parse_card;

    fn table(n: usize) -> GameEngine {
        let mut g = GameEngine::new_with_seed("TEST".into(), 42);
        for i in 0..n {
            g.add_or_reconnect_player(format!("p{i}"), format!("P{i}")).unwrap();
        }
        g
    }

    fn cur(g: &GameEngine) -> String {
        g.current_id.clone().expect("someone should be acting")
    }

    fn act(g: &mut GameEngine, a: Action) {
        let c = cur(g);
        g.act(&c, a).unwrap();
    }

    fn c(s: &str) -> Card {
        parse_card(s).unwrap()
    }

    /// Rig the deck so `holes[i]` goes to player i and `board` is the community.
    fn rig(g: &mut GameEngine, holes: &[[&str; 2]], board: [&str; 5]) {
        for (i, h) in holes.iter().enumerate() {
            g.players[i].hole = vec![c(h[0]), c(h[1])];
        }
        // Deck pops from the end: burn, flop x3, burn, turn, burn, river.
        let order = ["2c", board[0], board[1], board[2], "2c", board[3], "2c", board[4]];
        let mut deck: Vec<Card> = order.iter().rev().map(|s| c(s)).collect();
        // `rig` may duplicate burn cards; uniqueness doesn't matter for these tests.
        deck.truncate(8);
        g.deck = deck;
    }

    #[test]
    fn first_joiner_is_host_and_table_limit() {
        let mut g = table(9);
        assert_eq!(g.host_id.as_deref(), Some("p0"));
        assert!(g.add_or_reconnect_player("p9".into(), "Ten".into()).is_err());
        // Reconnect is fine.
        assert!(g.add_or_reconnect_player("p3".into(), "P3".into()).is_ok());
    }

    #[test]
    fn only_host_starts_and_needs_two() {
        let mut g = table(1);
        assert!(g.start_game("p0").is_err());
        g.add_or_reconnect_player("p1".into(), "P1".into()).unwrap();
        assert!(g.start_game("p1").is_err());
        g.start_game("p0").unwrap();
        assert_eq!(g.phase, Phase::Betting);
        assert!(g.players.iter().all(|p| p.hole.len() == 2));
    }

    #[test]
    fn blinds_and_first_to_act_three_handed() {
        let mut g = table(3);
        g.start_game("p0").unwrap();
        let d = g.idx(g.dealer_id.as_deref().unwrap()).unwrap();
        let sb = g.idx(g.sb_id.as_deref().unwrap()).unwrap();
        let bb = g.idx(g.bb_id.as_deref().unwrap()).unwrap();
        assert_eq!(sb, (d + 1) % 3);
        assert_eq!(bb, (d + 2) % 3);
        assert_eq!(g.players[sb].bet, 5);
        assert_eq!(g.players[bb].bet, 10);
        // UTG (= dealer when three-handed) acts first.
        assert_eq!(g.idx(&cur(&g)).unwrap(), d);
    }

    #[test]
    fn heads_up_dealer_posts_small_blind_and_acts_first_preflop() {
        let mut g = table(2);
        g.start_game("p0").unwrap();
        assert_eq!(g.dealer_id, g.sb_id);
        assert_eq!(g.current_id, g.dealer_id);
        act(&mut g, Action::Call);
        // BB gets the option.
        assert_eq!(g.current_id, g.bb_id);
        act(&mut g, Action::Check);
        assert_eq!(g.street, Street::Flop);
        assert_eq!(g.community.len(), 3);
        // Postflop the non-dealer (BB) acts first.
        assert_eq!(g.current_id, g.bb_id);
    }

    #[test]
    fn fold_wins_pot_and_chips_are_conserved() {
        let mut g = table(3);
        g.start_game("p0").unwrap();
        let total = g.total_chips();
        act(&mut g, Action::Raise { to: 30 });
        act(&mut g, Action::Fold);
        act(&mut g, Action::Fold);
        assert_eq!(g.phase, Phase::HandComplete);
        assert_eq!(g.total_chips(), total);
        let r = g.last_result.as_ref().unwrap();
        assert!(!r.showdown);
        assert_eq!(r.pots[0].amount, 25); // uncalled 20 of the raise is refunded: 10 + 5 + 10
    }

    #[test]
    fn check_not_allowed_facing_bet_and_min_raise_enforced() {
        let mut g = table(3);
        g.start_game("p0").unwrap();
        let c0 = cur(&g);
        assert!(g.act(&c0, Action::Check).is_err());
        assert!(g.act(&c0, Action::Raise { to: 15 }).is_err());
        g.act(&c0, Action::Raise { to: 20 }).unwrap();
        let c1 = cur(&g);
        // Previous raise was 10, so min re-raise is to 30.
        assert!(g.act(&c1, Action::Raise { to: 25 }).is_err());
        g.act(&c1, Action::Raise { to: 30 }).unwrap();
    }

    #[test]
    fn not_your_turn() {
        let mut g = table(3);
        g.start_game("p0").unwrap();
        let other = g.players.iter().find(|p| Some(&p.id) != g.current_id.as_ref()).unwrap().id.clone();
        assert!(g.act(&other, Action::Fold).is_err());
    }

    #[test]
    fn full_hand_to_showdown() {
        let mut g = table(2);
        g.start_game("p0").unwrap();
        let total = g.total_chips();
        rig(&mut g, &[["As", "Ah"], ["Ks", "Kh"]], ["2d", "7c", "9h", "Jd", "3s"]);
        act(&mut g, Action::Call);
        act(&mut g, Action::Check);
        for _ in 0..3 {
            act(&mut g, Action::Check);
            act(&mut g, Action::Check);
        }
        assert_eq!(g.phase, Phase::HandComplete);
        assert_eq!(g.total_chips(), total);
        let r = g.last_result.as_ref().unwrap();
        assert!(r.showdown);
        assert_eq!(r.pots.len(), 1);
        assert_eq!(r.pots[0].winners, vec!["p0".to_string()]);
        assert_eq!(g.players[0].chips, 1010);
        assert_eq!(g.players[1].chips, 990);
    }

    #[test]
    fn split_pot() {
        let mut g = table(2);
        g.start_game("p0").unwrap();
        rig(&mut g, &[["2h", "3h"], ["2d", "3d"]], ["As", "Ks", "Qd", "Jc", "Tc"]);
        act(&mut g, Action::Call);
        act(&mut g, Action::Check);
        for _ in 0..6 {
            act(&mut g, Action::Check);
        }
        let r = g.last_result.as_ref().unwrap();
        assert_eq!(r.pots[0].winners.len(), 2);
        assert_eq!(g.players[0].chips, 1000);
        assert_eq!(g.players[1].chips, 1000);
    }

    #[test]
    fn side_pots_with_short_all_in() {
        let mut g = table(3);
        g.players[0].chips = 100;
        g.start_game("p0").unwrap();
        // start_game resets stacks; set them again after the deal.
        for p in &mut g.players {
            p.chips += p.bet; // undo blinds
            p.bet = 0;
            p.committed = 0;
        }
        g.players[0].chips = 100;
        g.players[1].chips = 500;
        g.players[2].chips = 500;
        // Re-post blinds manually for a clean scenario.
        let sb = g.idx(g.sb_id.clone().unwrap().as_str()).unwrap();
        let bb = g.idx(g.bb_id.clone().unwrap().as_str()).unwrap();
        g.post(sb, 5, "SB");
        g.post(bb, 10, "BB");
        let total = g.total_chips();
        // p0 has the best hand, p1 second, p2 worst.
        rig(&mut g, &[["As", "Ah"], ["Ks", "Kh"], ["Qs", "Qh"]], ["2d", "7c", "9h", "Jd", "3s"]);
        // Everyone goes all-in preflop.
        while g.phase == Phase::Betting {
            act(&mut g, Action::AllIn);
        }
        assert_eq!(g.total_chips(), total);
        let r = g.last_result.clone().unwrap();
        assert_eq!(r.pots.len(), 2);
        assert_eq!(r.pots[0].amount, 300);
        assert_eq!(r.pots[0].winners, vec!["p0".to_string()]);
        assert_eq!(r.pots[1].amount, 800);
        assert_eq!(r.pots[1].winners, vec!["p1".to_string()]);
        assert_eq!(g.players[0].chips, 300);
        assert_eq!(g.players[1].chips, 800);
        assert_eq!(g.players[2].chips, 0);
    }

    #[test]
    fn uncalled_bet_is_refunded() {
        let mut g = table(2);
        g.start_game("p0").unwrap();
        act(&mut g, Action::Raise { to: 500 });
        act(&mut g, Action::Fold);
        let r = g.last_result.as_ref().unwrap();
        assert_eq!(r.pots[0].amount, 20);
        assert_eq!(g.total_chips(), 2000);
    }

    #[test]
    fn short_all_in_does_not_reopen_betting() {
        let mut g = table(3);
        g.start_game("p0").unwrap();
        // Order preflop: UTG(dealer) -> SB -> BB.
        let utg = g.idx(&cur(&g)).unwrap();
        let sb = g.idx(g.sb_id.as_deref().unwrap()).unwrap();
        let bb = g.idx(g.bb_id.as_deref().unwrap()).unwrap();
        g.players[bb].chips = 25; // BB has 35 total
        act(&mut g, Action::Raise { to: 30 }); // UTG raises to 30
        act(&mut g, Action::Call); // SB calls 30
        act(&mut g, Action::AllIn); // BB all-in to 35: short raise (5 < 20)
        // UTG must act again but may only call or fold.
        assert_eq!(g.idx(&cur(&g)).unwrap(), utg);
        let v = g.view_for_player(&g.players[utg].id.clone()).unwrap();
        assert!(!v.your_turn.unwrap().can_raise);
        assert!(g.act(&g.players[utg].id.clone(), Action::Raise { to: 100 }).is_err());
        act(&mut g, Action::Call);
        assert_eq!(g.idx(&cur(&g)).unwrap(), sb);
        act(&mut g, Action::Call);
        assert_eq!(g.street, Street::Flop);
    }

    #[test]
    fn everyone_all_in_runs_out_the_board() {
        let mut g = table(2);
        g.start_game("p0").unwrap();
        act(&mut g, Action::AllIn);
        act(&mut g, Action::Call);
        assert_eq!(g.phase, Phase::HandComplete);
        assert_eq!(g.community.len(), 5);
        assert_eq!(g.total_chips(), 2000);
    }

    #[test]
    fn game_over_when_one_player_left_with_chips() {
        let mut g = table(2);
        g.settings.allow_rebuy = false;
        g.start_game("p0").unwrap();
        rig(&mut g, &[["As", "Ah"], ["7s", "2h"]], ["Ad", "Kc", "9h", "Jd", "3s"]);
        act(&mut g, Action::AllIn);
        act(&mut g, Action::Call);
        assert_eq!(g.phase, Phase::HandComplete);
        let winner = g.players.iter().find(|p| p.chips == 2000).unwrap().id.clone();
        g.next_hand("p0").unwrap();
        assert_eq!(g.phase, Phase::GameOver);
        assert_eq!(g.winner_id, Some(winner));
    }

    #[test]
    fn rebuy_after_busting() {
        let mut g = table(3);
        g.start_game("p0").unwrap();
        let loser = g.players.iter().position(|p| Some(&p.id) == g.current_id.as_ref()).unwrap();
        g.players[loser].chips = 0;
        g.players[loser].folded = true;
        let id = g.players[loser].id.clone();
        g.players[loser].dealt_in = false;
        g.rebuy(&id).unwrap();
        assert_eq!(g.players[loser].chips, 1000);
        assert!(g.rebuy(&id).is_err());
    }

    #[test]
    fn timeout_folds_and_marks_away_then_autoacts() {
        let mut g = table(3);
        g.settings.turn_seconds = 10;
        g.set_clock(1_000);
        g.start_game("p0").unwrap();
        let first = cur(&g);
        g.set_clock(5_000);
        assert!(g.check_timeout("p0").is_err());
        g.set_clock(11_001);
        g.check_timeout("p0").unwrap();
        let i = g.idx(&first).unwrap();
        assert!(g.players[i].folded);
        assert!(g.players[i].timed_out);
        assert_ne!(g.current_id.as_deref(), Some(first.as_str()));
        // Finish the hand: nothing happens on its own between hands.
        while g.phase == Phase::Betting {
            act(&mut g, Action::Fold);
        }
        assert_eq!(g.phase, Phase::HandComplete);
        g.set_clock(999_999);
        assert!(g.check_timeout("p0").is_err());
        assert_eq!(g.phase, Phase::HandComplete);
        // Next hand: the timed-out player is dealt in and gets a normal turn.
        g.next_hand("p0").unwrap();
        assert!(!g.players[i].timed_out);
        while g.current_id.as_deref() != Some(first.as_str()) && g.phase == Phase::Betting {
            let c = cur(&g);
            let a = if g.players[g.idx(&c).unwrap()].bet >= g.current_bet { Action::Check } else { Action::Call };
            g.act(&c, a).unwrap();
        }
        if g.phase == Phase::Betting {
            assert_eq!(g.current_id.as_deref(), Some(first.as_str()), "timed-out player must get to act");
        }
    }

    #[test]
    fn leaving_mid_hand_folds_and_removes_after_hand() {
        let mut g = table(3);
        g.start_game("p0").unwrap();
        let c0 = cur(&g);
        let leaver = if c0 == "p0" { "p1".to_string() } else { c0.clone() };
        g.leave(&leaver).unwrap();
        assert!(g.player(&leaver).unwrap().folded);
        while g.phase == Phase::Betting {
            let c = cur(&g);
            let a = if g.players[g.idx(&c).unwrap()].bet >= g.current_bet { Action::Check } else { Action::Call };
            g.act(&c, a).unwrap();
        }
        g.next_hand("p0").unwrap();
        assert!(g.player(&leaver).is_none());
        assert_eq!(g.phase, Phase::Betting);
    }

    #[test]
    fn views_hide_other_hole_cards() {
        let mut g = table(3);
        g.start_game("p0").unwrap();
        let v = g.view_for_player("p1").unwrap();
        for s in &v.seats {
            if s.id == "p1" {
                assert_eq!(s.cards.len(), 2);
            } else {
                assert!(s.cards.is_empty());
                assert!(s.has_cards);
            }
        }
        let spec = g.view_for_spectator();
        assert!(spec.seats.iter().all(|s| s.cards.is_empty()));
        assert!(spec.your_cards.is_empty());
    }

    #[test]
    fn dealer_button_rotates() {
        let mut g = table(4);
        g.start_game("p0").unwrap();
        let d1 = g.idx(g.dealer_id.as_deref().unwrap()).unwrap();
        while g.phase == Phase::Betting {
            act(&mut g, Action::Fold);
        }
        g.next_hand("p0").unwrap();
        let d2 = g.idx(g.dealer_id.as_deref().unwrap()).unwrap();
        assert_eq!(d2, (d1 + 1) % 4);
    }

    #[test]
    fn random_games_conserve_chips() {
        for seed in 0..200u64 {
            let mut g = GameEngine::new_with_seed("R".into(), seed);
            let n = 2 + (seed % 8) as usize;
            for i in 0..n {
                g.add_or_reconnect_player(format!("p{i}"), format!("P{i}")).unwrap();
            }
            g.start_game("p0").unwrap();
            let total = g.total_chips();
            let mut rng = SimpleRng::new(seed * 7 + 1);
            for _ in 0..30 {
                let mut guard = 0;
                while g.phase == Phase::Betting {
                    guard += 1;
                    assert!(guard < 500, "hand did not terminate");
                    let id = cur(&g);
                    let v = g.view_for_player(&id).unwrap();
                    let t = v.your_turn.unwrap();
                    let a = match rng.below(6) {
                        0 => Action::Fold,
                        1 | 2 => Action::Call,
                        3 if t.can_raise => Action::Raise { to: t.min_raise_to },
                        4 => Action::AllIn,
                        _ if t.can_check => Action::Check,
                        _ => Action::Call,
                    };
                    g.act(&id, a).unwrap();
                    assert_eq!(g.total_chips(), total);
                }
                assert_eq!(g.total_chips(), total);
                if g.phase == Phase::HandComplete {
                    g.next_hand("p0").unwrap();
                }
                if g.phase == Phase::GameOver {
                    break;
                }
            }
        }
    }

    #[test]
    fn engine_state_round_trips_through_json() {
        let mut g = table(3);
        g.start_game("p0").unwrap();
        let json = serde_json::to_string(&g).unwrap();
        let back: GameEngine = serde_json::from_str(&json).unwrap();
        assert_eq!(back.current_id, g.current_id);
        assert_eq!(back.players.len(), 3);
    }

    #[test]
    fn stats_track_wins_showdowns_and_history() {
        let mut g = table(2);
        g.start_game("p0").unwrap();
        rig(&mut g, &[["As", "Ah"], ["Ks", "Kh"]], ["2d", "7c", "9h", "Jd", "3s"]);
        act(&mut g, Action::Raise { to: 30 }); // dealer raises preflop
        act(&mut g, Action::Call);
        for _ in 0..6 {
            act(&mut g, Action::Check);
        }
        assert_eq!(g.phase, Phase::HandComplete);
        let s0 = g.stats.iter().find(|s| s.id == "p0").unwrap().clone();
        let s1 = g.stats.iter().find(|s| s.id == "p1").unwrap().clone();
        assert_eq!(s0.hands_played, 1);
        assert_eq!(s0.hands_won, 1);
        assert_eq!(s0.showdowns_won, 1);
        assert_eq!(s1.showdowns, 1);
        assert_eq!(s1.showdowns_won, 0);
        assert_eq!(s0.biggest_pot_won, 60);
        assert_eq!(s0.best_hand.as_deref(), Some("Pair of Aces"));
        assert_eq!(s0.chip_history.last().unwrap().chips, 1030);
        assert_eq!(s0.chip_history.first().unwrap().chips, 1000);
        // Whoever was dealer raised (vpip + pfr); the BB called a raise (vpip only).
        let dealer = g.dealer_id.clone().unwrap();
        let sd = g.stats.iter().find(|s| s.id == dealer).unwrap();
        assert_eq!((sd.vpip, sd.pfr), (1, 1));
        assert_eq!(g.biggest_pot.as_ref().unwrap().amount, 60);
        assert_eq!(g.best_hand.as_ref().unwrap().hand, "Pair of Aces");
        let v = g.view_for_player("p0").unwrap();
        assert_eq!(v.seats.iter().find(|s| s.id == "p0").unwrap().last_delta, Some(30));
        assert!(v.game_stats.is_none());
    }

    #[test]
    fn host_can_end_game_mid_hand_and_everyone_gets_stats() {
        let mut g = table(3);
        g.set_clock(1_000);
        g.start_game("p0").unwrap();
        while g.phase == Phase::Betting {
            act(&mut g, Action::Fold);
        }
        g.next_hand("p0").unwrap();
        act(&mut g, Action::Raise { to: 40 });
        assert!(g.end_game("p1").is_err());
        g.set_clock(61_000);
        g.end_game("p0").unwrap();
        assert_eq!(g.phase, Phase::GameOver);
        assert_eq!(g.total_chips(), 3000);
        let v = g.view_for_player("p2").unwrap();
        let st = v.game_stats.expect("stats at game over");
        assert_eq!(st.hands_played, 1);
        assert_eq!(st.duration_ms, 60_000);
        assert_eq!(st.players.len(), 3);
        assert_eq!(st.players[0].rank, 1);
        assert!(st.players.windows(2).all(|w| w[0].stats.chips >= w[1].stats.chips));
        assert_eq!(st.players.iter().map(|r| r.net).sum::<i64>(), 0);
        assert!(st.players.iter().all(|r| r.stats.hands_played == 1));
        // Spectators see the stats too.
        assert!(g.view_for_spectator().game_stats.is_some());
        // JSON for the client flattens the stats into each row.
        let json = serde_json::to_value(&st).unwrap();
        assert!(json["players"][0]["hands_won"].is_number());
    }
}
