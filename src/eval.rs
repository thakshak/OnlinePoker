//! Cards and poker hand evaluation.
//!
//! A card is a `u8` in `0..52`: `rank_index * 4 + suit`, where `rank_index` is
//! `0..13` for 2..A and `suit` is `0..4` for spades, hearts, diamonds, clubs.

pub type Card = u8;

const RANK_CHARS: &[u8; 13] = b"23456789TJQKA";
const SUIT_CHARS: &[u8; 4] = b"shdc";

/// Rank value 2..=14 (ace high).
pub fn rank(card: Card) -> u8 {
    card / 4 + 2
}

pub fn suit(card: Card) -> u8 {
    card % 4
}

/// Two-character label such as `"As"`, `"Td"`, `"2c"`.
pub fn card_str(card: Card) -> String {
    let r = RANK_CHARS[(card / 4) as usize] as char;
    let s = SUIT_CHARS[(card % 4) as usize] as char;
    format!("{r}{s}")
}

/// Parse a card label like `"As"` (used by tests).
pub fn parse_card(s: &str) -> Option<Card> {
    let b = s.as_bytes();
    if b.len() != 2 {
        return None;
    }
    let r = RANK_CHARS.iter().position(|&c| c == b[0].to_ascii_uppercase())?;
    let su = SUIT_CHARS.iter().position(|&c| c == b[1].to_ascii_lowercase())?;
    Some((r * 4 + su) as Card)
}

pub const HIGH_CARD: u32 = 0;
pub const PAIR: u32 = 1;
pub const TWO_PAIR: u32 = 2;
pub const TRIPS: u32 = 3;
pub const STRAIGHT: u32 = 4;
pub const FLUSH: u32 = 5;
pub const FULL_HOUSE: u32 = 6;
pub const QUADS: u32 = 7;
pub const STRAIGHT_FLUSH: u32 = 8;

fn encode(category: u32, kickers: &[u8]) -> u32 {
    let mut score = category << 20;
    for (i, k) in kickers.iter().take(5).enumerate() {
        score |= (*k as u32) << (16 - 4 * i as u32);
    }
    score
}

/// Score exactly five cards. Higher is better; equal scores tie.
pub fn eval5(cards: &[Card; 5]) -> u32 {
    let mut ranks: Vec<u8> = cards.iter().map(|&c| rank(c)).collect();
    ranks.sort_unstable_by(|a, b| b.cmp(a));
    let is_flush = cards.iter().all(|&c| suit(c) == suit(cards[0]));

    let mut uniq = ranks.clone();
    uniq.dedup();
    let straight_high = if uniq.len() == 5 {
        if uniq[0] - uniq[4] == 4 {
            Some(uniq[0])
        } else if uniq == [14, 5, 4, 3, 2] {
            Some(5)
        } else {
            None
        }
    } else {
        None
    };

    if let Some(high) = straight_high {
        return encode(if is_flush { STRAIGHT_FLUSH } else { STRAIGHT }, &[high]);
    }
    if is_flush {
        return encode(FLUSH, &ranks);
    }

    // Group by count desc, then rank desc.
    let mut groups: Vec<(u8, u8)> = Vec::new(); // (count, rank)
    for &r in &uniq {
        let count = ranks.iter().filter(|&&x| x == r).count() as u8;
        groups.push((count, r));
    }
    groups.sort_unstable_by(|a, b| b.cmp(a));
    let ordered: Vec<u8> = groups.iter().map(|g| g.1).collect();
    let category = match (groups[0].0, groups.get(1).map(|g| g.0).unwrap_or(0)) {
        (4, _) => QUADS,
        (3, 2) => FULL_HOUSE,
        (3, _) => TRIPS,
        (2, 2) => TWO_PAIR,
        (2, _) => PAIR,
        _ => HIGH_CARD,
    };
    encode(category, &ordered)
}

/// Best five-card hand out of 5..=7 cards. Returns the score and the five cards used.
pub fn best_hand(cards: &[Card]) -> (u32, [Card; 5]) {
    assert!(cards.len() >= 5, "need at least five cards");
    let n = cards.len();
    let mut best = (0u32, [0u8; 5]);
    let mut first = true;
    for a in 0..n {
        for b in a + 1..n {
            for c in b + 1..n {
                for d in c + 1..n {
                    for e in d + 1..n {
                        let hand = [cards[a], cards[b], cards[c], cards[d], cards[e]];
                        let s = eval5(&hand);
                        if first || s > best.0 {
                            best = (s, hand);
                            first = false;
                        }
                    }
                }
            }
        }
    }
    best
}

pub fn category_name(score: u32) -> &'static str {
    match score >> 20 {
        STRAIGHT_FLUSH => {
            if (score >> 16) & 0xF == 14 {
                "Royal Flush"
            } else {
                "Straight Flush"
            }
        }
        QUADS => "Four of a Kind",
        FULL_HOUSE => "Full House",
        FLUSH => "Flush",
        STRAIGHT => "Straight",
        TRIPS => "Three of a Kind",
        TWO_PAIR => "Two Pair",
        PAIR => "Pair",
        _ => "High Card",
    }
}

fn rank_word(r: u32, plural: bool) -> &'static str {
    let (s, p) = match r {
        2 => ("Two", "Twos"),
        3 => ("Three", "Threes"),
        4 => ("Four", "Fours"),
        5 => ("Five", "Fives"),
        6 => ("Six", "Sixes"),
        7 => ("Seven", "Sevens"),
        8 => ("Eight", "Eights"),
        9 => ("Nine", "Nines"),
        10 => ("Ten", "Tens"),
        11 => ("Jack", "Jacks"),
        12 => ("Queen", "Queens"),
        13 => ("King", "Kings"),
        _ => ("Ace", "Aces"),
    };
    if plural {
        p
    } else {
        s
    }
}

/// Human description such as "Full House, Kings full of Twos".
pub fn describe(score: u32) -> String {
    let k = |i: u32| (score >> (16 - 4 * i)) & 0xF;
    match score >> 20 {
        STRAIGHT_FLUSH if k(0) == 14 => "Royal Flush".to_string(),
        STRAIGHT_FLUSH => format!("Straight Flush, {} high", rank_word(k(0), false)),
        QUADS => format!("Four of a Kind, {}", rank_word(k(0), true)),
        FULL_HOUSE => format!(
            "Full House, {} full of {}",
            rank_word(k(0), true),
            rank_word(k(1), true)
        ),
        FLUSH => format!("Flush, {} high", rank_word(k(0), false)),
        STRAIGHT => format!("Straight, {} high", rank_word(k(0), false)),
        TRIPS => format!("Three of a Kind, {}", rank_word(k(0), true)),
        TWO_PAIR => format!(
            "Two Pair, {} and {}",
            rank_word(k(0), true),
            rank_word(k(1), true)
        ),
        PAIR => format!("Pair of {}", rank_word(k(0), true)),
        _ => format!("High Card, {}", rank_word(k(0), false)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cards(s: &str) -> Vec<Card> {
        s.split_whitespace().map(|c| parse_card(c).unwrap()).collect()
    }

    fn score(s: &str) -> u32 {
        best_hand(&cards(s)).0
    }

    #[test]
    fn card_labels_round_trip() {
        for c in 0..52u8 {
            assert_eq!(parse_card(&card_str(c)), Some(c));
        }
    }

    #[test]
    fn categories() {
        assert_eq!(category_name(score("As Ks Qs Js Ts")), "Royal Flush");
        assert_eq!(category_name(score("9s Ks Qs Js Ts")), "Straight Flush");
        assert_eq!(category_name(score("9s 9h 9d 9c Ts")), "Four of a Kind");
        assert_eq!(category_name(score("9s 9h 9d Tc Ts")), "Full House");
        assert_eq!(category_name(score("2s 9s 4s Js Ts")), "Flush");
        assert_eq!(category_name(score("As 2h 3d 4c 5s")), "Straight");
        assert_eq!(category_name(score("9s 9h 9d 2c Ts")), "Three of a Kind");
        assert_eq!(category_name(score("9s 9h 2d 2c Ts")), "Two Pair");
        assert_eq!(category_name(score("9s 9h 3d 2c Ts")), "Pair");
        assert_eq!(category_name(score("9s 7h 3d 2c Ts")), "High Card");
    }

    #[test]
    fn ordering() {
        // Wheel loses to six-high straight.
        assert!(score("As 2h 3d 4c 5s") < score("6s 2h 3d 4c 5s"));
        // Kicker decides.
        assert!(score("As Ah Kd 4c 3s") > score("As Ah Qd 4c 3s"));
        // Two pair: higher top pair wins.
        assert!(score("Ks Kh 2d 2c 3s") > score("Qs Qh Jd Jc As"));
        // Full house trips rank first.
        assert!(score("3s 3h 3d Ac As") > score("2s 2h 2d Kc Ks"));
        // Flush beats straight.
        assert!(score("2s 4s 6s 8s Ts") > score("9h Th Jd Qc Ks"));
    }

    #[test]
    fn best_of_seven() {
        let (s, _) = best_hand(&cards("As Ad Kh Kd 7c 7s 2h"));
        assert_eq!(describe(s), "Two Pair, Aces and Kings");
        let (s, _) = best_hand(&cards("2h 3h 4h 5h 9c Ah Kd"));
        assert_eq!(describe(s), "Straight Flush, Five high");
        // Board plays: identical scores tie.
        let board = "As Ks Qs Js Ts";
        assert_eq!(score(&format!("{board} 2h 3d")), score(&format!("{board} 4c 5c")));
    }
}
