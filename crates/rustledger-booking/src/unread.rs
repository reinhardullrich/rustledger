//! The accounts whose running inventory booking never reads.
//!
//! [`crate::BookingEngine`] keeps an [`rustledger_core::Inventory`] per
//! account, and adds every posting it applies to its account's
//! ([`rustledger_core::Inventory::add_with_total`]). On a ledger that holds
//! nothing at cost that is most of booking's work, and most of it is never
//! read: the engine reads an account's inventory only to book a posting ON
//! that account that
//!
//! - carries a cost spec: lot matching, the reduction-or-augmentation
//!   question, `{*}` and AVERAGE pools, and the currency of a `{}` written
//!   without one (`resolve_elided_currencies`'s third step);
//! - writes a units number without its currency (`Assets:A  10`), which takes
//!   the account's one held currency (`resolve_elided_currencies`'s units
//!   step);
//! - needs an amount inferred during booking.
//!
//! The engine is the loader's own (`run_booking`), dropped when booking ends:
//! nothing after booking (regular plugins, validation, pads) can reach it, so
//! those readers are not this module's concern. Each of them keeps its own
//! inventories (the validator's replay already skips the accounts it does not
//! read, `TrackedAccounts` in `rustledger-validate`).
//!
//! Accounts with only fully specified costless postings need no inventory.
//! Addition is exact at every magnitude. Keep accounts with elided amounts.
//!
//! Debug builds check both halves on every booking: a read of an account this
//! says is never read panics (`BookingEngine::held`), and every skipped
//! posting is still added to a shadow inventory that must accept it.
//!
//! This is a deliberate second statement of when booking reads an inventory,
//! beside the readers themselves; `BookingEngine::held` names this module
//! back. A new read in booking goes through `held`, and if it reads the
//! account of a posting this module treats as skippable, [`UnreadInventories::of`]
//! must keep that account too: the debug assertion in `held` is what fails
//! first, on every debug test and fuzz run that reaches the new read.

use rustc_hash::FxHashSet;
use rustledger_core::{Account, Directive, IncompleteAmount};

/// The accounts whose inventory [`crate::BookingEngine`] may read.
///
/// Every other account's is never read while booking the stream it was
/// computed from, so the engine need not keep it
/// ([`crate::BookingEngine::with_unread_inventories`]).
///
/// Every account booking may read retains its inventory.
#[derive(Debug, Clone, Default)]
pub struct UnreadInventories {
    /// Accounts with a posting at cost, a units number with no currency, or
    /// units booking solves.
    read: FxHashSet<Account>,
}

impl UnreadInventories {
    /// Scan `directives`, the exact stream about to be booked, in any order.
    #[must_use]
    pub fn of<'a>(directives: impl IntoIterator<Item = &'a Directive>) -> Self {
        let mut read: FxHashSet<Account> = FxHashSet::default();
        for directive in directives {
            let Directive::Transaction(txn) = directive else {
                continue;
            };
            for posting in &txn.postings {
                if (posting.cost.is_some()
                    || !matches!(posting.units, Some(IncompleteAmount::Complete(_))))
                    && !read.contains(&posting.account)
                {
                    read.insert(posting.account.clone());
                }
            }
        }
        Self { read }
    }

    /// Whether booking never reads `account`'s inventory.
    #[must_use]
    #[inline]
    pub fn skips(&self, account: &Account) -> bool {
        !self.read.contains(account)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustledger_core::dec;
    use rustledger_core::{Amount, CostSpec, Number, Posting, Span, Spanned, Transaction};

    fn txn(postings: Vec<Posting>) -> Directive {
        let date = rustledger_core::naive_date(2024, 1, 2).expect("valid date");
        Directive::Transaction(
            postings
                .into_iter()
                .enumerate()
                .fold(Transaction::new(date, "t"), |t, (i, p)| {
                    t.with_posting(Spanned::new(p, Span::new(i, i + 1)))
                }),
        )
    }

    fn account(name: &str) -> Account {
        name.into()
    }

    #[test]
    fn test_unread_inventories_skips_written_costless_accounts() {
        let ledger = [txn(vec![
            Posting::new("Assets:A", Amount::new(dec!(1.00), "USD")),
            Posting::new("Assets:B", Amount::new(dec!(-1.00), "USD")),
        ])];
        let unread = UnreadInventories::of(&ledger);
        assert!(unread.skips(&account("Assets:A")));
        assert!(unread.skips(&account("Assets:B")));
    }

    #[test]
    fn test_unread_inventories_keeps_an_account_with_a_cost_spec() {
        // The cost-less posting to the same account is kept too: lot matching
        // and AVERAGE pools read the account's cost-less positions.
        let ledger = [
            txn(vec![
                Posting::new("Assets:Stock", Amount::new(dec!(-1), "HOOL")),
                Posting::new("Assets:Cash", Amount::new(dec!(1), "HOOL")),
            ]),
            txn(vec![
                Posting::new("Assets:Stock", Amount::new(dec!(1), "HOOL"))
                    .with_cost(CostSpec::default()),
                Posting::auto("Assets:Cash"),
            ]),
        ];
        let unread = UnreadInventories::of(&ledger);
        assert!(!unread.skips(&account("Assets:Stock")));
        assert!(!unread.skips(&account("Assets:Cash")));
    }

    #[test]
    fn test_unread_inventories_keeps_a_units_number_without_currency() {
        let ledger = [txn(vec![
            Posting::with_incomplete("Assets:A", IncompleteAmount::NumberOnly(dec!(5))),
            Posting::new("Assets:B", Amount::new(dec!(-5), "USD")),
        ])];
        let unread = UnreadInventories::of(&ledger);
        assert!(!unread.skips(&account("Assets:A")));
        assert!(unread.skips(&account("Assets:B")));
    }

    #[test]
    fn test_unread_inventories_keeps_a_currency_without_number() {
        let ledger = [txn(vec![
            Posting::with_incomplete("Assets:A", IncompleteAmount::CurrencyOnly("USD".into())),
            Posting::new("Assets:B", Amount::new(dec!(-5), "USD")),
        ])];
        let unread = UnreadInventories::of(&ledger);
        assert!(!unread.skips(&account("Assets:A")));
    }

    #[test]
    fn large_costless_postings_can_be_skipped() {
        let big = Number::from_i128_with_scale(6 * 10_i128.pow(26), 0);
        let ledger = [txn(vec![
            Posting::new("Assets:A", Amount::new(big.clone(), "USD")),
            Posting::new("Assets:B", Amount::new(big, "USD")),
        ])];
        assert!(UnreadInventories::of(&ledger).skips(&account("Assets:A")));
    }

    #[test]
    fn test_unread_inventories_ignores_balance_pad_and_close() {
        // These are read by the validator's own inventories, never by
        // booking's engine, so they keep nothing here.
        let date = rustledger_core::naive_date(2024, 1, 3).expect("valid date");
        let ledger = [
            txn(vec![
                Posting::new("Assets:A", Amount::new(dec!(1), "USD")),
                Posting::new("Equity:B", Amount::new(dec!(-1), "USD")),
            ]),
            Directive::Balance(rustledger_core::Balance::new(
                date,
                "Assets:A",
                Amount::new(dec!(1), "USD"),
            )),
            Directive::Pad(rustledger_core::Pad::new(date, "Assets:A", "Equity:B")),
            Directive::Close(rustledger_core::Close::new(date, "Assets:A")),
        ];
        let unread = UnreadInventories::of(&ledger);
        assert!(unread.skips(&account("Assets:A")));
        assert!(unread.skips(&account("Equity:B")));
    }
}
