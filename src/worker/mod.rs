//! Fleet v2's worker (docs/fleet-v2.md §8): execution capacity that takes
//! attempts and drives its own local Rex. In M1 it's embedded in `wh serve`.

pub mod journal;
pub mod signer;
