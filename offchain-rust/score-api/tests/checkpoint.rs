use num_bigint::BigUint;
use std::str::FromStr;
use usd8_score_api::{
    IncrementalScoreError, TokenScoreSnapshot, advance_token_checkpoint, allocate_token_scores,
    live_score_per_second, new_token_checkpoint, token_numerator,
};
use usd8_settlement::Address;
use usd8_settlement::chain::{RatePoint, ScoredToken};

fn address(value: &str) -> Address {
    Address::from_str(value).unwrap()
}

fn token() -> ScoredToken {
    ScoredToken {
        token: address("0x0000000000000000000000000000000000001000"),
        decimals: 18,
        rates: vec![
            RatePoint {
                from_block: 2,
                rate: BigUint::from(2_000_000_000_000_000_000u64),
            },
            RatePoint {
                from_block: 6,
                rate: BigUint::from(1_000_000_000_000_000_000u64),
            },
        ],
    }
}

/// 40 leave in block 4 and 10 come back in block 8.
fn balances() -> Vec<(u64, BigUint)> {
    vec![(4, BigUint::from(60u8)), (8, BigUint::from(70u8))]
}

#[test]
fn persisted_incremental_checkpoint_matches_one_shot_replay() {
    let scored = token();
    let mut one_shot =
        new_token_checkpoint(&scored, 2, BigUint::from(100u8), format!("0x{:064x}", 2));
    advance_token_checkpoint(
        &mut one_shot,
        &scored,
        &balances(),
        10,
        format!("0x{:064x}", 10),
    )
    .unwrap();

    let mut incremental =
        new_token_checkpoint(&scored, 2, BigUint::from(100u8), format!("0x{:064x}", 2));
    advance_token_checkpoint(
        &mut incremental,
        &scored,
        &balances()[..1],
        5,
        format!("0x{:064x}", 5),
    )
    .unwrap();
    advance_token_checkpoint(
        &mut incremental,
        &scored,
        &balances()[1..],
        10,
        format!("0x{:064x}", 10),
    )
    .unwrap();

    assert_eq!(incremental, one_shot);
    assert_eq!(
        token_numerator(&incremental, &scored, 10).unwrap(),
        BigUint::from(900u16) * BigUint::from(1_000_000_000_000_000_000u64),
    );
}

#[test]
fn balances_out_of_order_or_outside_the_replayed_blocks_are_rejected() {
    let scored = token();
    let one = BigUint::from(1u8);
    for balances in [
        vec![(2, one.clone())],
        vec![(11, one.clone())],
        vec![(5, one.clone()), (5, one.clone())],
        vec![(6, one.clone()), (5, one.clone())],
    ] {
        let mut checkpoint = new_token_checkpoint(&scored, 2, one.clone(), format!("0x{:064x}", 2));
        assert!(matches!(
            advance_token_checkpoint(
                &mut checkpoint,
                &scored,
                &balances,
                10,
                format!("0x{:064x}", 10)
            ),
            Err(IncrementalScoreError::InvalidTransferOrder)
        ));
    }
}

#[test]
fn reference_score_is_visible_while_available_score_is_matured() {
    let unit = BigUint::from(1_000_000_000_000_000_000u64);
    let breakdown = usd8_score_api::score_breakdown(
        &(BigUint::from(8u8) * &unit),
        &BigUint::from(0u8),
        &BigUint::from(0u8),
    );

    assert_eq!(breakdown.gross_earned_score, BigUint::from(8u8));
    assert_eq!(breakdown.matured_gross_earned_score, BigUint::from(0u8));
    assert_eq!(breakdown.available_score, BigUint::from(0u8));
}

#[test]
fn token_score_rounding_remainder_preserves_the_total() {
    let unit = BigUint::from(1_000_000_000_000_000_000u64);
    let numerators = vec![
        &unit + (&unit * BigUint::from(6u8) / BigUint::from(10u8)),
        &unit * BigUint::from(2u8) + (&unit * BigUint::from(6u8) / BigUint::from(10u8)),
    ];

    let scores = allocate_token_scores(&numerators);

    assert_eq!(scores, vec![BigUint::from(1u8), BigUint::from(3u8)]);
    assert_eq!(scores.iter().sum::<BigUint>(), BigUint::from(4u8));
}

#[test]
fn live_rate_uses_the_checkpoint_balance_and_twelve_second_block_target() {
    let unit = BigUint::from(1_000_000_000_000_000_000u64);
    let scored = ScoredToken {
        token: address("0x0000000000000000000000000000000000001000"),
        decimals: 18,
        rates: vec![RatePoint {
            from_block: 2,
            rate: unit.clone(),
        }],
    };
    let checkpoint = new_token_checkpoint(
        &scored,
        2,
        BigUint::from(12u8) * &unit,
        format!("0x{:064x}", 2),
    );

    assert_eq!(
        live_score_per_second(&checkpoint, &scored, 2).unwrap(),
        unit,
    );
}

#[test]
fn token_score_snapshot_uses_the_existing_score_response_shape() {
    let value = serde_json::to_value(TokenScoreSnapshot {
        token: "0x0000000000000000000000000000000000001000".to_owned(),
        balance: "20000000000000000000".to_owned(),
        gross_earned_score: "1200000000000000000".to_owned(),
        gross_score_per_second: "10000000000000".to_owned(),
    })
    .unwrap();

    assert_eq!(
        value,
        serde_json::json!({
            "token": "0x0000000000000000000000000000000000001000",
            "balance": "20000000000000000000",
            "grossEarnedScore": "1200000000000000000",
            "grossScorePerSecond": "10000000000000"
        })
    );
}

#[test]
fn persisted_checkpoint_rejects_historical_rate_edits() {
    let scored = token();
    let mut checkpoint =
        new_token_checkpoint(&scored, 2, BigUint::from(100u8), format!("0x{:064x}", 2));
    let mut edited = scored.clone();
    edited.rates[0].rate += BigUint::from(1u8);
    let error = advance_token_checkpoint(&mut checkpoint, &edited, &[], 3, format!("0x{:064x}", 3))
        .unwrap_err();
    assert!(matches!(error, IncrementalScoreError::RateHistoryMismatch));
}

#[test]
fn persisted_checkpoint_rejects_malformed_numeric_state() {
    let scored = token();
    let mut checkpoint =
        new_token_checkpoint(&scored, 2, BigUint::from(100u8), format!("0x{:064x}", 2));
    checkpoint.account.balance = "01".to_owned();
    let error = token_numerator(&checkpoint, &scored, 2).unwrap_err();
    assert!(matches!(
        error,
        IncrementalScoreError::Malformed("account.balance")
    ));
}

#[test]
fn persisted_checkpoint_rejects_retroactive_rate_append() {
    let scored = token();
    let mut checkpoint =
        new_token_checkpoint(&scored, 2, BigUint::from(100u8), format!("0x{:064x}", 2));
    advance_token_checkpoint(&mut checkpoint, &scored, &[], 7, format!("0x{:064x}", 7)).unwrap();
    checkpoint.rates.pop();
    let error = advance_token_checkpoint(&mut checkpoint, &scored, &[], 8, format!("0x{:064x}", 8))
        .unwrap_err();
    assert!(matches!(error, IncrementalScoreError::RetroactiveRate));
}
