//! The maturing schedule must let a client move the holding cutoff forward with
//! the clock and land on the same matured score a full replay would compute.

use num_bigint::BigUint;
use num_traits::Zero;
use std::str::FromStr;
use usd8_score_api::{
    MaturingRatePoint, WindowBalanceEvent, advance_token_checkpoint, balance_events,
    live_score_per_second, maturing_schedule, new_token_checkpoint, token_numerator,
};
use usd8_settlement::Address;
use usd8_settlement::chain::{RatePoint, ScoredToken, TokenTransfer};

const WAD: u64 = 1_000_000_000_000_000_000;
const START: u64 = 100;
const CUTOFF: u64 = 300;
const REFERENCE: u64 = 600;

fn address(value: &str) -> Address {
    Address::from_str(value).unwrap()
}

fn account() -> Address {
    address("0x000000000000000000000000000000000000a11c")
}

fn other() -> Address {
    address("0x000000000000000000000000000000000000b0b0")
}

fn tokens(n: u64) -> BigUint {
    BigUint::from(n) * BigUint::from(WAD)
}

/// 3 score per token per day (the mainnet USD8 rate), doubled at block 450.
fn token() -> ScoredToken {
    ScoredToken {
        token: address("0x0000000000000000000000000000000000001000"),
        decimals: 18,
        rates: vec![
            RatePoint {
                from_block: START,
                rate: BigUint::from(416_666_666_666_666u64),
            },
            RatePoint {
                from_block: 450,
                rate: BigUint::from(833_333_333_333_333u64),
            },
        ],
    }
}

fn transfer(
    from: Address,
    to: Address,
    value: BigUint,
    block_number: u64,
    log_index: u64,
) -> TokenTransfer {
    TokenTransfer {
        from,
        to,
        value,
        block_number,
        log_index,
    }
}

/// Deposit before the cutoff, a deposit and a partial withdrawal inside the
/// window, and a self-transfer that changes nothing.
fn history() -> Vec<TokenTransfer> {
    let (me, them) = (account(), other());
    vec![
        transfer(them, me, tokens(20), 150, 0),
        transfer(them, me, tokens(30), 400, 0),
        transfer(me, me, tokens(5), 410, 0),
        transfer(me, them, tokens(4), 520, 0),
        transfer(me, them, tokens(6), 520, 1),
    ]
}

fn hash(block: u64) -> String {
    format!("0x{block:064x}")
}

/// Full replay of every transfer up to `block`, as the score service would do.
fn replay_to(block: u64) -> usd8_score_api::TokenCheckpoint {
    let scored = token();
    let mut checkpoint = new_token_checkpoint(&scored, START, BigUint::zero(), hash(START));
    let transfers: Vec<_> = history()
        .into_iter()
        .filter(|t| t.block_number <= block)
        .collect();
    advance_token_checkpoint(
        &mut checkpoint,
        &scored,
        account(),
        &transfers,
        block,
        hash(block),
    )
    .unwrap();
    checkpoint
}

fn matured_score_at(cutoff: u64) -> BigUint {
    token_numerator(&replay_to(cutoff), &token(), cutoff).unwrap() / BigUint::from(WAD)
}

fn window_events() -> Vec<WindowBalanceEvent> {
    let at_cutoff = replay_to(CUTOFF);
    let start = BigUint::from_str(&at_cutoff.account.balance).unwrap();
    let in_window: Vec<_> = history()
        .into_iter()
        .filter(|t| t.block_number > CUTOFF && t.block_number <= REFERENCE)
        .collect();
    balance_events(&start, account(), &in_window)
        .unwrap()
        .into_iter()
        .map(|(block, balance)| WindowBalanceEvent {
            token: token().token.to_string(),
            block: block.to_string(),
            balance: balance.to_string(),
        })
        .collect()
}

fn schedule() -> Vec<MaturingRatePoint> {
    maturing_schedule(
        &[token()],
        &[replay_to(CUTOFF)],
        &window_events(),
        CUTOFF,
        REFERENCE,
    )
    .unwrap()
}

/// What a client computes: matured score at the snapshot cutoff plus each
/// schedule rate over the 12-second blocks the cutoff has moved through.
fn predicted_matured_at(cutoff: u64) -> BigUint {
    let points = schedule();
    let mut total = matured_score_at(CUTOFF);
    for (index, point) in points.iter().enumerate() {
        let from: u64 = point.from_block.parse().unwrap();
        let to = points
            .get(index + 1)
            .map_or(u64::MAX, |next| next.from_block.parse().unwrap());
        let overlap = cutoff.min(to).saturating_sub(from);
        total += BigUint::from_str(&point.score_per_second).unwrap() * BigUint::from(overlap * 12);
    }
    total
}

#[test]
fn balance_events_keep_the_last_balance_per_block_and_ignore_self_transfers() {
    let events = window_events();
    let blocks_and_balances: Vec<_> = events
        .iter()
        .map(|e| (e.block.as_str(), e.balance.clone()))
        .collect();
    assert_eq!(
        blocks_and_balances,
        vec![
            ("400", tokens(50).to_string()),
            ("410", tokens(50).to_string()),
            ("520", tokens(40).to_string())
        ],
    );
}

#[test]
fn schedule_starts_at_the_maturing_rate_and_ends_at_the_live_rate() {
    let scored = token();
    let points = schedule();
    assert_eq!(points.first().unwrap().from_block, CUTOFF.to_string());
    assert_eq!(
        points.first().unwrap().score_per_second,
        live_score_per_second(&replay_to(CUTOFF), &scored, CUTOFF)
            .unwrap()
            .to_string(),
    );
    assert_eq!(
        points.last().unwrap().score_per_second,
        live_score_per_second(&replay_to(REFERENCE), &scored, REFERENCE)
            .unwrap()
            .to_string(),
    );
    // Deposit at 400, rate doubling at 450, withdrawal at 520; the self-transfer
    // at 410 leaves the rate unchanged and adds no point.
    let blocks: Vec<_> = points.iter().map(|p| p.from_block.as_str()).collect();
    assert_eq!(blocks, vec!["300", "400", "450", "520"]);
}

#[test]
fn moving_the_cutoff_with_the_schedule_matches_a_full_replay() {
    for cutoff in [
        CUTOFF, 350, 399, 400, 401, 449, 450, 451, 519, 520, 521, 599, 600, 700, 1_000,
    ] {
        let predicted = predicted_matured_at(cutoff);
        let actual = matured_score_at(cutoff);
        let difference = if predicted > actual {
            &predicted - &actual
        } else {
            &actual - &predicted
        };
        // Per-second rates are rounded down, so the client may trail by under
        // 12 wei of score per block moved (far below the 0.0001 displayed).
        assert!(
            difference <= BigUint::from(12 * (cutoff - CUTOFF) + 1),
            "cutoff {cutoff}: predicted {predicted}, replay {actual}",
        );
    }
}

#[test]
fn steady_holder_has_one_schedule_point_so_cooldown_stays_flat() {
    let points = maturing_schedule(
        &[ScoredToken {
            rates: vec![RatePoint {
                from_block: START,
                rate: BigUint::from(416_666_666_666_666u64),
            }],
            ..token()
        }],
        &[replay_to(CUTOFF)],
        &[],
        CUTOFF,
        REFERENCE,
    )
    .unwrap();
    assert_eq!(points.len(), 1);
}

#[test]
fn new_holder_matures_nothing_until_the_cutoff_reaches_the_deposit() {
    // Deposit only inside the window: zero at the cutoff, then the deposit rate.
    let scored = ScoredToken {
        rates: vec![RatePoint {
            from_block: START,
            rate: BigUint::from(416_666_666_666_666u64),
        }],
        ..token()
    };
    let empty = new_token_checkpoint(&scored, CUTOFF, BigUint::zero(), hash(CUTOFF));
    let events = vec![WindowBalanceEvent {
        token: scored.token.to_string(),
        block: "500".into(),
        balance: tokens(20).to_string(),
    }];
    let points = maturing_schedule(&[scored], &[empty], &events, CUTOFF, REFERENCE).unwrap();
    assert_eq!(
        points[0],
        MaturingRatePoint {
            from_block: "300".into(),
            score_per_second: "0".into()
        }
    );
    assert_eq!(points[1].from_block, "500");
    assert_ne!(points[1].score_per_second, "0");
}
