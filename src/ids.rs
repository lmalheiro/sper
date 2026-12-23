//! The set of the transaction IDs that the deposits and withdrawals of a run
//! have taken, applied or rejected, and the capacity of a run.
//!
//! The thread that reads the input admits the transaction ID of each deposit
//! and withdrawal, in input order, before it hands the row on: a transaction
//! ID is new when no deposit or withdrawal before it took it, whatever its
//! client. A dispute, resolve or chargeback is not admitted, as its
//! transaction ID names the withdrawal that it references.
//!
//! [`TransactionIds`] keeps the IDs in a `RoaringBitmap`, which stores them
//! compressed: from 2 to 4 bytes for each ID in a container of at most 4,096
//! IDs that share their high 16 bits, and 8 KiB for a container of more. It
//! holds no more IDs than the capacity of a run, [`CAPACITY`].

use roaring::RoaringBitmap;

/// The capacity of a run: the most distinct transaction IDs of deposits and
/// withdrawals that a run keeps, 50,000,000.
pub const CAPACITY: u64 = 50_000_000;

/// Whether the transaction ID of a deposit or a withdrawal is new.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// No deposit or withdrawal before it took the ID; the set now holds it.
    New,
    /// A deposit or withdrawal before it took the ID.
    Repeated,
    /// The ID is new, but the set already holds as many IDs as the capacity
    /// allows: the run stops at its row. The set does not take it.
    PastCapacity,
}

/// The transaction IDs that the deposits and withdrawals of a run have
/// taken, with their count and the capacity of the run.
#[derive(Clone, Debug, PartialEq)]
pub struct TransactionIds {
    /// The IDs taken so far.
    set: RoaringBitmap,
    /// The number of IDs in the set, kept apart, as `RoaringBitmap::len`
    /// adds up the sizes of all the set's containers each time it is called.
    count: u64,
    /// The most IDs that the set takes.
    capacity: u64,
}

impl TransactionIds {
    /// An empty set, which takes at most `capacity` IDs.
    pub fn new(capacity: u64) -> TransactionIds {
        TransactionIds {
            set: RoaringBitmap::new(),
            count: 0,
            capacity,
        }
    }

    /// The most IDs that the set takes.
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Admits the transaction ID `tx` of a deposit or a withdrawal, and
    /// tells whether it is new.
    ///
    /// While the count is below the capacity, the ID is inserted, with one
    /// search of the set, and the count goes up by one if it is new. Once
    /// the count equals the capacity, the ID is only looked up: one that the
    /// set holds is repeated, and one that it does not hold is past the
    /// capacity, and is not inserted. The count thus never exceeds the
    /// capacity, and adding one to it cannot overflow.
    pub fn admit(&mut self, tx: u32) -> Admission {
        if self.count < self.capacity {
            if self.set.insert(tx) {
                self.count += 1;
                Admission::New
            } else {
                Admission::Repeated
            }
        } else if self.set.contains(tx) {
            Admission::Repeated
        } else {
            Admission::PastCapacity
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Admission, CAPACITY, TransactionIds};

    /// An ID is new once, and repeated after that, at either end of the
    /// range of IDs.
    #[test]
    fn an_id_is_new_once() {
        let mut ids = TransactionIds::new(CAPACITY);
        for tx in [7, 0, u32::MAX] {
            assert_eq!(ids.admit(tx), Admission::New, "{tx}");
            assert_eq!(ids.admit(tx), Admission::Repeated, "{tx}");
        }
        assert_eq!(ids.count, 3);
        assert_eq!(ids.set.len(), 3);
    }

    /// IDs whose high 16 bits differ go to different containers, and are
    /// each new, though their low 16 bits are the same.
    #[test]
    fn ids_of_different_containers_are_apart() {
        let mut ids = TransactionIds::new(CAPACITY);
        let txs = [0x0000_0005, 0x0001_0005, 0x7fff_0005, 0xffff_0005];
        for tx in txs {
            assert_eq!(ids.admit(tx), Admission::New, "{tx:#x}");
        }
        for tx in txs {
            assert_eq!(ids.admit(tx), Admission::Repeated, "{tx:#x}");
        }
        assert_eq!(ids.count, 4);
    }

    /// Past 4,096 IDs with the same high 16 bits, their container becomes a
    /// bitmap; each ID stays new once, and repeated after.
    #[test]
    fn a_full_container_keeps_its_ids() {
        let mut ids = TransactionIds::new(CAPACITY);
        let txs: Vec<u32> = (0..4_097).map(|i| 0x0003_0000 + 3 * i).collect();
        for &tx in &txs {
            assert_eq!(ids.admit(tx), Admission::New, "{tx}");
        }
        for &tx in &txs {
            assert_eq!(ids.admit(tx), Admission::Repeated, "{tx}");
        }
        assert_eq!(ids.admit(0x0003_0001), Admission::New);
        assert_eq!(ids.count, 4_098);
        assert_eq!(ids.set.len(), 4_098);
    }

    /// At its capacity, the set takes no new ID: each one is past the
    /// capacity, again if it comes again, while the IDs that it holds are
    /// repeated.
    #[test]
    fn no_new_id_past_the_capacity() {
        let mut ids = TransactionIds::new(3);
        assert_eq!(ids.capacity(), 3);
        for tx in [10, 20, 30] {
            assert_eq!(ids.admit(tx), Admission::New);
        }
        assert_eq!(ids.admit(40), Admission::PastCapacity);
        assert_eq!(ids.admit(40), Admission::PastCapacity);
        for tx in [10, 20, 30] {
            assert_eq!(ids.admit(tx), Admission::Repeated);
        }
        assert_eq!(ids.count, 3);
        assert!(!ids.set.contains(40));
    }

    /// A repeated ID below the capacity does not count toward it.
    #[test]
    fn a_repeated_id_does_not_count() {
        let mut ids = TransactionIds::new(2);
        assert_eq!(ids.admit(1), Admission::New);
        assert_eq!(ids.admit(1), Admission::Repeated);
        assert_eq!(ids.admit(2), Admission::New);
        assert_eq!(ids.admit(3), Admission::PastCapacity);
    }

    /// With a capacity of zero, every ID is past it.
    #[test]
    fn a_capacity_of_zero_takes_no_id() {
        let mut ids = TransactionIds::new(0);
        for tx in [0, 1, u32::MAX] {
            assert_eq!(ids.admit(tx), Admission::PastCapacity);
        }
        assert_eq!(ids.count, 0);
    }

    /// The capacity of a run is 50,000,000 IDs.
    #[test]
    fn the_capacity_of_a_run() {
        assert_eq!(CAPACITY, 50_000_000);
    }
}
