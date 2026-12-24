//! Tells a real difference from luck, however often someone looks.

use serde::{Deserialize, Serialize};

/// Parts of the stake put on each new number. Small ones win on small differences, large ones on
/// large differences.
const BETS: [f64; 5] = [0.05, 0.1, 0.2, 0.4, 0.8];

/// A bet that numbers from -1 to 1 are above zero on average.
///
/// It starts with a stake of 1. If they are not, no way of betting makes the stake grow on average,
/// so it reaches 100 at some point with a chance of at most 1 in 100. That holds for any
/// distribution, and with a look after every number. (Ville's inequality; see Waudby-Smith and
/// Ramdas, "Estimating means of bounded random variables by betting".)
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Evidence {
    /// Logarithm of what each of [`BETS`] has made of its share.
    won: [f64; BETS.len()],
}

impl Evidence {
    pub(super) fn add(&mut self, number: f64) {
        let number = number.clamp(-1.0, 1.0);
        for (won, bet) in self.won.iter_mut().zip(BETS) {
            *won += (bet * number).ln_1p();
        }
    }

    /// What the stake has grown to.
    pub(super) fn odds(&self) -> f64 {
        self.won.iter().map(|won| won.exp()).sum::<f64>() / BETS.len() as f64
    }
}
