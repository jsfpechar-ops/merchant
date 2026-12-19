//! Integer generalized-second-price auction for sponsored-product placements (`05b`).
//!
//! Money and relevance never touch a float here: a bid is integer minor units, relevance is basis
//! points (`0..=10_000`), and the rank score is an `i128` product of the two. That is what makes the
//! auction auditable — the same bids always produce the same winner, the same clearing price and the
//! same tie-breaks, and `reserve <= clearing <= bid` holds for every winner by construction.

use serde::{Deserialize, Serialize};

/// Minimum clearing step above the next-ranked competitor (1 minor unit).
pub const GSP_MIN_STEP_MINOR: i64 = 1;

/// Basis points in `1.0000`, the top of the relevance scale.
pub const RELEVANCE_SCALE_BP: u32 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuctionBid {
    pub line_item_id: i64,
    pub sponsor_id: i64,
    /// Integer minor units, never a float.
    pub bid_minor: i64,
    /// Basis points `0..=10_000`; `10_000` is fully relevant.
    pub relevance_score_bp: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuctionWinner {
    pub line_item_id: i64,
    pub sponsor_id: i64,
    /// `bid_minor * relevance_score_bp` as an `i128`, so no product can overflow.
    pub rank_score: i128,
    pub clearing_price_minor: i64,
}

impl AuctionBid {
    pub fn rank_score(&self) -> i128 {
        i128::from(self.bid_minor) * i128::from(self.relevance_score_bp)
    }

    fn eligible(&self, reserve_price_minor: i64, relevance_floor_bp: u32) -> bool {
        self.bid_minor >= 0
            && self.relevance_score_bp <= RELEVANCE_SCALE_BP
            && self.bid_minor >= reserve_price_minor
            && self.relevance_score_bp >= relevance_floor_bp
    }
}

/// Smallest integer amount the winner can pay and still outrank `next_rank_score`.
fn equivalent_bid(next_rank_score: i128, winner_relevance_bp: u32) -> i64 {
    if winner_relevance_bp == 0 {
        return 0;
    }
    let divisor = i128::from(winner_relevance_bp);
    let ceil = (next_rank_score + divisor - 1) / divisor;
    i64::try_from(ceil).unwrap_or(i64::MAX)
}

/// Deterministic integer GSP auction (zero floats):
///
/// 1. Drop bids below the reserve price or the relevance floor.
/// 2. Sort descending by `(rank_score, bid_minor, -line_item_id)`, so ties are broken by the higher
///    bid and then by the older line item — never by iteration order.
/// 3. Keep at most `max_slots` winners; the caller's `n + 2` backup SKUs live in the creative payload,
///    not in the auction.
/// 4. Charge winner `i` the integer equivalent of the next-ranked competitor plus one minor unit,
///    clamped into `[reserve, own bid]`. The last winner (no runner-up) pays the reserve.
pub fn run_gsp_auction(
    bids: &[AuctionBid],
    reserve_price_minor: i64,
    relevance_floor_bp: u32,
    max_slots: usize,
) -> Vec<AuctionWinner> {
    if max_slots == 0 {
        return Vec::new();
    }
    let reserve = reserve_price_minor.max(0);

    let mut eligible: Vec<&AuctionBid> = bids
        .iter()
        .filter(|bid| bid.eligible(reserve, relevance_floor_bp))
        .collect();
    eligible.sort_by(|left, right| {
        right
            .rank_score()
            .cmp(&left.rank_score())
            .then(right.bid_minor.cmp(&left.bid_minor))
            .then(left.line_item_id.cmp(&right.line_item_id))
    });

    let mut winners = Vec::new();
    for (index, bid) in eligible.iter().take(max_slots).enumerate() {
        let clearing = match eligible.get(index + 1) {
            Some(next) => {
                let next_equivalent = equivalent_bid(next.rank_score(), bid.relevance_score_bp);
                (next_equivalent + GSP_MIN_STEP_MINOR)
                    .max(reserve)
                    .min(bid.bid_minor)
            }
            None => reserve.min(bid.bid_minor),
        };
        winners.push(AuctionWinner {
            line_item_id: bid.line_item_id,
            sponsor_id: bid.sponsor_id,
            rank_score: bid.rank_score(),
            clearing_price_minor: clearing.max(0),
        });
    }
    winners
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn bid(line_item_id: i64, sponsor_id: i64, bid_minor: i64, bp: u32) -> AuctionBid {
        AuctionBid {
            line_item_id,
            sponsor_id,
            bid_minor,
            relevance_score_bp: bp,
        }
    }

    #[test]
    fn the_documented_four_bid_auction_clears_as_specified() {
        let bids = [
            bid(1, 10, 500, 8_000),
            bid(2, 20, 400, 10_000),
            bid(3, 30, 100, 10_000),
            bid(4, 40, 900, 2_000),
        ];
        let winners = run_gsp_auction(&bids, 200, 5_000, 2);

        assert_eq!(
            winners.iter().map(|w| w.line_item_id).collect::<Vec<_>>(),
            vec![1, 2],
            "C is below the reserve and D below the relevance floor"
        );
        assert_eq!(winners[0].rank_score, 4_000_000);
        assert_eq!(
            winners[0].clearing_price_minor, 500,
            "A pays the integer equivalent of B's rank at A's relevance, capped at its own bid"
        );
        assert_eq!(winners[1].rank_score, 4_000_000);
        assert_eq!(
            winners[1].clearing_price_minor, 200,
            "the last winner pays the reserve"
        );
        for winner in &winners {
            assert!(winner.clearing_price_minor >= 200);
            let own = bids
                .iter()
                .find(|b| b.line_item_id == winner.line_item_id)
                .expect("bid");
            assert!(winner.clearing_price_minor <= own.bid_minor);
        }
    }

    #[test]
    fn a_single_bidder_pays_the_reserve() {
        let winners = run_gsp_auction(&[bid(7, 10, 500, 10_000)], 200, 0, 1);
        assert_eq!(winners.len(), 1);
        assert_eq!(winners[0].clearing_price_minor, 200);
    }

    #[test]
    fn an_auction_without_eligible_bids_has_no_winner() {
        assert!(run_gsp_auction(&[], 200, 0, 3).is_empty());
        assert!(run_gsp_auction(&[bid(1, 10, 100, 10_000)], 200, 0, 3).is_empty());
        assert!(run_gsp_auction(&[bid(1, 10, 500, 1_000)], 200, 5_000, 3).is_empty());
        assert!(run_gsp_auction(&[bid(1, 10, 500, 10_000)], 200, 0, 0).is_empty());
    }

    #[test]
    fn ties_break_on_the_higher_bid_then_on_the_older_line_item() {
        let winners = run_gsp_auction(&[bid(9, 90, 200, 10_000), bid(4, 40, 400, 5_000)], 0, 0, 2);
        assert_eq!(
            winners.iter().map(|w| w.line_item_id).collect::<Vec<_>>(),
            vec![4, 9],
            "equal rank: the higher integer bid wins"
        );

        let same_bid =
            run_gsp_auction(&[bid(9, 90, 200, 10_000), bid(4, 40, 200, 10_000)], 0, 0, 2);
        assert_eq!(
            same_bid.iter().map(|w| w.line_item_id).collect::<Vec<_>>(),
            vec![4, 9],
            "equal rank and bid: the older line item wins, deterministically"
        );
    }

    #[test]
    fn a_full_relevance_winner_never_pays_more_than_the_runner_up() {
        let winners = run_gsp_auction(
            &[bid(1, 10, 1_000, 10_000), bid(2, 20, 900, 10_000)],
            100,
            0,
            1,
        );
        assert_eq!(
            winners[0].clearing_price_minor, 901,
            "second price plus one minor unit"
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn every_winner_stays_between_the_reserve_and_its_own_bid(
            raw in proptest::collection::vec((0i64..5_000, 0u32..=10_000u32), 0..8),
            reserve in 0i64..500,
            floor in 0u32..=10_000u32,
            slots in 0usize..4,
        ) {
            let bids: Vec<AuctionBid> = raw
                .iter()
                .enumerate()
                .map(|(index, (bid_minor, bp))| bid(index as i64 + 1, 10, *bid_minor, *bp))
                .collect();
            let winners = run_gsp_auction(&bids, reserve, floor, slots);

            prop_assert!(winners.len() <= slots);
            for winner in &winners {
                let own = bids
                    .iter()
                    .find(|candidate| candidate.line_item_id == winner.line_item_id)
                    .expect("winner must be an input bid");
                prop_assert!(winner.clearing_price_minor >= reserve.max(0));
                prop_assert!(winner.clearing_price_minor <= own.bid_minor);
                prop_assert!(own.relevance_score_bp >= floor);
                prop_assert!(own.bid_minor >= reserve);
            }
        }

        #[test]
        fn the_auction_is_deterministic_and_rank_ordered(
            raw in proptest::collection::vec((0i64..5_000, 0u32..=10_000u32), 0..8),
            reserve in 0i64..500,
        ) {
            let bids: Vec<AuctionBid> = raw
                .iter()
                .enumerate()
                .map(|(index, (bid_minor, bp))| bid(index as i64 + 1, 10, *bid_minor, *bp))
                .collect();
            let first = run_gsp_auction(&bids, reserve, 0, 8);
            let again = run_gsp_auction(&bids, reserve, 0, 8);
            prop_assert_eq!(&first, &again);
            for pair in first.windows(2) {
                prop_assert!(pair[0].rank_score >= pair[1].rank_score);
            }
        }
    }
}
