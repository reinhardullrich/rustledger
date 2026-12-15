//! The running `balance` column of `SELECT` and `JOURNAL`.

use std::collections::BTreeMap;

use rustledger_booking::BookingEngine;
use rustledger_core::{
    Account, BookingMethod, Inventory, NaiveDate, Position, Posting, Spanned, Transaction,
};

/// The positions of the rows so far, as one inventory: the running `balance`
/// column, bean-query's "everything selected so far".
///
/// A plain sum of positions, except that a pooled account is presented as
/// its pool, as `BALANCES` and `sum(position)` present it (#2543). Summed
/// plainly, a sale from a pooled account is a negative lot at the pool's
/// cost, which matches none of the lots bought, so after a sale the column
/// listed both lots bought plus the sale as a negative lot: `2 X {200 USD}
/// 1 X {100 USD} -1 X {167 USD}` for an account holding `2 X {167 USD}`.
///
/// So each pooled account's rows are realized as `sum(position)` realizes a
/// group of them (`realize_group`): each transaction's rows on the
/// account, as one transaction, replayed through the account engine in
/// booking's order, then presented by `rustledger_booking::present_inventory`.
/// A row partway through a transaction shows that transaction's rows so far,
/// tried on a copy of the engine; the transaction is committed when the
/// caller ends it ([`Self::end_transaction`]). Replaying row by row instead
/// read a short and a long bought in one transaction as a short and its
/// cover.
///
/// The rows of an account that booking cannot realize (a WHERE keeping a sale
/// but not what it sold from) keep the plain sum, unmerged, as `sum(position)`
/// does. A longer run of rows cannot be realized either, so the account stays
/// on the plain sum.
///
/// Ordinary postings update a shared inventory so snapshots share unchanged
/// lots. Only an explicit merge changes previously posted lots in place.
/// AVERAGE accounts contribute their small, separately presented pools.
#[derive(Debug)]
pub(super) struct RunningBalance {
    /// Accounts without any pool.
    plain: Inventory,
    /// Plain positions plus accounts with explicit lot merges.
    merged: Option<Inventory>,
    /// Each pooled account with a row so far. Ordered, so a row's positions
    /// come out in one order every run.
    pooled: BTreeMap<Account, PooledAccount>,
}

/// One pooled account's rows.
#[derive(Debug)]
struct PooledAccount {
    /// The account's rows of the transactions already ended, realized.
    committed: BookingEngine,
    /// The current transaction's rows on the account so far.
    pending: Vec<Spanned<Posting>>,
    /// `committed` with `pending` replayed: committed when the transaction
    /// ends.
    tried: Option<BookingEngine>,
    /// The plain sum of the rows: the view once they cannot be realized.
    plain: Inventory,
    /// Booking could not realize the rows.
    unrealized: bool,
    /// Only AVERAGE accounts need a separate presentation on every row.
    average: Option<Inventory>,
}

impl RunningBalance {
    /// An empty running balance.
    pub(super) fn new() -> Self {
        Self {
            plain: Inventory::new_shared(),
            merged: None,
            pooled: BTreeMap::new(),
        }
    }

    pub(super) fn add_plain(&mut self, position: Position) {
        if let Some(total) = &mut self.merged {
            total.add(position.clone());
        }
        self.plain.add(position);
    }

    /// Add a row: `posting`, whose position is `position`, in a transaction
    /// dated `date`. `method` is set for AVERAGE and explicit merge accounts.
    /// Every row of one transaction comes before that transaction's
    /// [`Self::end_transaction`].
    pub(super) fn add(
        &mut self,
        posting: &Spanned<Posting>,
        date: NaiveDate,
        position: Position,
        method: Option<BookingMethod>,
    ) {
        let Some(method) = method else {
            self.add_plain(position);
            return;
        };
        let account = &posting.account;
        let acc = self
            .pooled
            .entry(account.clone())
            .or_insert_with(|| PooledAccount {
                committed: BookingEngine::with_method(method),
                pending: Vec::new(),
                tried: None,
                plain: Inventory::new(),
                unrealized: false,
                average: (method == BookingMethod::Average).then(Inventory::new),
            });
        acc.plain.add(position.clone());
        let mut rebuild = posting.cost.as_ref().is_some_and(|cost| cost.merge);
        if !acc.unrealized {
            acc.pending.push(posting.clone());
            let mut rows = Transaction::new(date, "");
            rows.postings.clone_from(&acc.pending);
            let mut tried = acc.committed.clone();
            if tried.replay_transaction(&rows).is_ok() {
                if let Some(view) = &mut acc.average {
                    *view = tried.inventory(account).cloned().unwrap_or_default();
                    rustledger_booking::present_inventory(method, view);
                } else if !rebuild
                    && let Some(previous) = acc
                        .tried
                        .as_ref()
                        .unwrap_or(&acc.committed)
                        .inventory(account)
                    && previous.is_booking_reduction(
                        &position.units,
                        posting.cost.as_deref(),
                        method,
                    )
                {
                    // A sale can reduce an undated pool even though its posting
                    // displays the sale date. Apply only the lots replay changed.
                    let mut delta = Inventory::new();
                    for lot in previous.positions() {
                        delta.add(lot.neg());
                    }
                    if let Some(current) = tried.inventory(account) {
                        delta.merge(current);
                    }
                    self.merged
                        .get_or_insert_with(|| self.plain.clone())
                        .merge(&delta);
                    acc.tried = Some(tried);
                    return;
                }
                acc.tried = Some(tried);
            } else {
                rebuild = true;
                acc.unrealized = true;
                acc.pending.clear();
                acc.tried = None;
            }
        }
        if let Some(view) = &mut acc.average {
            if acc.unrealized {
                view.clone_from(&acc.plain);
            }
        } else if rebuild {
            // A merge replaces the previous lots. Rebuild once from the
            // selected account histories, including partial transactions.
            let mut total = self.plain.clone();
            for (name, pool) in &self.pooled {
                if pool.average.is_some() {
                    continue;
                }
                if pool.unrealized {
                    total.merge(&pool.plain);
                } else if let Some(inv) = pool
                    .tried
                    .as_ref()
                    .unwrap_or(&pool.committed)
                    .inventory(name)
                {
                    total.merge(inv);
                }
            }
            self.merged = Some(total);
        } else {
            // An augmentation changes only the new posting's lot.
            self.merged
                .get_or_insert_with(|| self.plain.clone())
                .add(position);
        }
    }

    /// End the current transaction: its rows on each pooled account are
    /// committed, as one transaction.
    pub(super) fn end_transaction(&mut self) {
        for acc in self.pooled.values_mut() {
            if let Some(tried) = acc.tried.take() {
                acc.committed = tried;
            }
            acc.pending.clear();
        }
    }

    /// The balance as of the rows added so far.
    pub(super) fn snapshot(&self) -> Inventory {
        let mut out = self.merged.as_ref().unwrap_or(&self.plain).clone();
        for view in self.pooled.values().filter_map(|acc| acc.average.as_ref()) {
            out.merge(view);
        }
        out
    }
}
