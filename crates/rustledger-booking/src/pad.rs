//! Pad directive processing and transaction reconstruction.
//!
//! This module provides functionality to:
//! - Process pad directives and calculate padding amounts
//! - Generate synthetic transactions representing padding adjustments
//!
//! # Pad Processing
//!
//! A `pad` directive inserts a synthetic transaction between the `pad` date and
//! the next `balance` assertion to make the balance match. The synthetic transaction
//! transfers funds from the source account to the target account.
//!
//! ```beancount
//! 2024-01-01 pad Assets:Bank Equity:Opening-Balances
//! 2024-01-02 balance Assets:Bank 1000.00 USD
//! ```
//!
//! This generates a synthetic transaction (matching Python beancount's format):
//! ```beancount
//! 2024-01-01 P "(Padding inserted for Balance of 1000.00 USD for difference 1000.00 USD)"
//!   Assets:Bank             1000.00 USD
//!   Equity:Opening-Balances -1000.00 USD
//! ```

use rustc_hash::{FxHashMap, FxHashSet};
use rustledger_core::Number;
use rustledger_core::{
    Account, Amount, Cost, Currency, Directive, NaiveDate, Position, Posting, Spanned, Transaction,
};
use std::collections::BTreeMap;
use std::ops::Neg;

/// Prefix of the narration carried by every synth pad transaction
/// produced by this crate (the format string used inside the
/// private `create_padding_transaction` constructor).
///
/// Together with [`is_synthesized_pad`], lets consumers distinguish
/// pad-synth transactions from user-written `P`-flag transactions
/// (`P` is a valid user flag in beancount). The narration prefix
/// matches Python beancount's format and is preserved end-to-end
/// through the booking and merge steps.
pub const SYNTH_PAD_NARRATION_PREFIX: &str = "(Padding inserted for Balance of ";

/// Returns `true` iff `txn` is a pad-synth transaction produced by
/// this crate.
///
/// Checks the `P` flag AND the [`SYNTH_PAD_NARRATION_PREFIX`].
/// A bare flag check would conflate user-written `P`-flag
/// transactions with synth pads.
#[must_use]
pub fn is_synthesized_pad(txn: &Transaction) -> bool {
    txn.flag == 'P'
        && txn
            .narration
            .as_str()
            .starts_with(SYNTH_PAD_NARRATION_PREFIX)
}

/// Whether the ledger inserts explicitly requested pad entries.
///
/// Beancount pads through its `beancount.ops.pad` plugin. It adds that
/// plugin to every load in its default `plugin_processing_mode`; under
/// `option "plugin_processing_mode" "raw"` it runs only the plugins the
/// file declares, so a `pad` inserts nothing unless the file declares
/// `plugin "beancount.ops.pad"` (#3239). A view that padded regardless
/// showed balances that beancount's own (`bean-query`) do not. A
/// [`Padding`] that is not [`Self::is_inserted`] makes every pad
/// computation here derive nothing, so a view reads the directives as
/// written.
///
/// Built from a ledger's options by `rustledger_loader::Options::padding`;
/// [`Self::DEFAULT`] is for a caller holding no ledger options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Padding {
    inserted: bool,
}

impl Padding {
    /// Insert explicitly requested pads.
    pub const DEFAULT: Self = Self::new(true);

    /// Select whether the pad plugin runs.
    #[must_use]
    pub const fn new(inserted: bool) -> Self {
        Self { inserted }
    }

    /// Whether padding is inserted at all.
    #[must_use]
    pub fn is_inserted(self) -> bool {
        self.inserted
    }
}

/// Result of processing pad directives.
///
/// This holds only what `process_pads` *derives* from the input: the
/// synthesized padding transactions and any errors. It deliberately
/// does NOT echo the input directives back — the caller already owns
/// that slice, so cloning it into the result was pure waste on every
/// call (a full deep-clone of the directive stream the caller then
/// discarded). Callers that want the source merged with the synth
/// transactions for balance math should use [`merge_with_padding`].
#[derive(Debug, Clone, Default)]
pub struct PadResult {
    /// Synthetic padding transactions generated.
    pub padding_transactions: Vec<Transaction>,
    /// Where each of [`Self::padding_transactions`] came from, in the same
    /// order: the `pad` that produced it and the `balance` it satisfies.
    /// Beancount gives a padding entry the `pad`'s source location and its
    /// postings the `balance`'s, so a query reports both (#2825).
    pub padding_origins: Vec<PadOrigin>,
    /// Errors for unused pads and padding lots held at cost.
    pub errors: Vec<PadError>,
}

/// The directives a padding transaction came from: indices into the slice
/// [`process_pads`] was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PadOrigin {
    /// The `pad` directive that produced the transaction.
    pub pad: usize,
    /// The `balance` assertion the transaction satisfies.
    pub balance: usize,
}

/// Error during pad processing.
#[derive(Debug, Clone)]
pub struct PadError {
    /// Date of the error.
    pub date: NaiveDate,
    /// Error message.
    pub message: String,
    /// Account involved.
    pub account: Option<rustledger_core::Account>,
}

impl PadError {
    /// Create a new pad error.
    pub fn new(date: NaiveDate, message: impl Into<String>) -> Self {
        Self {
            date,
            message: message.into(),
            account: None,
        }
    }

    /// Add account context.
    pub fn with_account(mut self, account: impl Into<rustledger_core::Account>) -> Self {
        self.account = Some(account.into());
        self
    }
}

/// The pad rule, beancount's `pad` plugin (`beancount/ops/pad.py`).
///
/// Each account with a `pad` is a pad group, walked on its own:
///
/// - A group sees the balances on its account AND on its sub-accounts. Each
///   is compared against the group's own running amount: the real postings
///   of the account and its sub-accounts, plus the padding this group has
///   inserted (beancount's `pad_balance`). Another group's padding is no
///   part of it, whether it went into a sub-account or came out of the
///   group's account as that pad's source (#2901).
/// - The pad a balance can use is the group's latest `pad` before it (its
///   `active_pad`). A pad superseded by a later one is never used again, and
///   comes out unused if it never padded.
/// - A balance in a currency uses up that currency for the group until the
///   next `pad` (`padded_lots`), whatever its difference, and so does a
///   balance on a sub-account: `pad A`, `balance A:B 30` (held),
///   `balance A 100` pads nothing and fails the second balance.
/// - A pad inserts the exact difference. An unused pad is
///   an `Unused Pad entry`, even if a balance reached it.
///
/// The padding goes into the group's account, whichever account the balance
/// is on. [`plan_pads`] is its one caller, and walks the ledger in booking
/// order, so the pads a group has seen when a balance comes are the ones
/// before it (a same-date `pad` sorts after the `balance`, #2150).
#[derive(Debug, Default)]
struct PadTracker {
    /// The pad groups, by account: one for every account a `pad` names,
    /// made before the walk so each holds every posting under it from the
    /// first one on, as beancount's `pad_balance` does.
    groups: FxHashMap<Account, PadGroup>,
    /// Every `pad`, in walk order.
    pads: Vec<TrackedPad>,
    /// Each account's rank: the order the walk first met it, as beancount's
    /// `realization.postings_by_account` keys its accounts. Beancount
    /// collects a group's postings account by account in that order and
    /// stable-sorts them by date, type and line, and one transaction's
    /// postings share a line, so they enter `pad_balance` in account rank
    /// order, not as written ([`Self::post_transaction`]).
    ranks: FxHashMap<Account, usize>,
    /// Whether an account falls in some group (is a group's account or under
    /// one), by account, so a posting outside every group costs one lookup.
    covered: FxHashMap<Account, bool>,
    /// Whether the order postings enter a group can show: only in an
    /// "Attempt to pad an entry with cost" message, so only when a posting
    /// under some group carries a cost. Without one, the ranks are not
    /// built and a transaction's postings are not sorted.
    ordered: bool,
}

/// One account's pads (one of beancount's per-account walks).
#[derive(Debug, Default)]
struct PadGroup {
    /// The active pad, an index into [`PadTracker::pads`].
    active: Option<usize>,
    /// Currencies a balance has asserted since the active pad
    /// (`padded_lots`): they are compared, not padded.
    padded_lots: FxHashSet<Currency>,
    /// The units of the real postings to the account and its sub-accounts,
    /// per currency, moved by each posting (`PadTracker::post`), so a
    /// balance reads its amount without summing the subtree.
    real: RunningTotals,
    /// The padding this group has inserted, per currency.
    padded: FxHashMap<Currency, Number>,
    /// Beancount's `pad_balance` itself: the real postings under the account
    /// and the group's own padding, as positions (lots at cost included) in
    /// the order they came. The "pad an entry with cost" check reads it.
    held: GroupInventory,
}

/// Running units per currency, by hash, so a group holding many currencies
/// stays linear. Number promotes and reduces each running sum as needed.
#[derive(Debug, Default)]
struct RunningTotals(FxHashMap<Currency, Number>);
impl RunningTotals {
    fn add(&mut self, currency: &Currency, number: Number) {
        *self.0.entry(currency.clone()).or_default() += number;
    }
    fn get(&self, currency: &Currency) -> Number {
        self.0.get(currency).cloned().unwrap_or_default()
    }
}

/// A lot of a [`GroupInventory`]: its currency and its cost, beancount's
/// `Inventory` key.
type LotKey = (Currency, Option<Cost>);

/// An inventory that behaves as beancount's `Inventory.add_position`: a
/// position joins the one with the same currency and cost, a lot that nets
/// to zero is dropped, and positions keep the order they were first added
/// (a dropped one that comes back goes last, as a Python `dict` key does).
/// That order is what beancount's stable sort leaves ties in when it prints
/// the inventory. A joined lot takes the incoming posting's cost object, as
/// `add_amount` rebuilds the position with it: `{10 USD}` joined by an equal
/// `{10.00 USD, 2024-01-02}` prints as the latter.
#[derive(Debug, Default)]
struct GroupInventory {
    /// Each lot's place in `order`, its units, and the cost it prints with
    /// (equal to the key's, but as last written).
    lots: FxHashMap<LotKey, (u64, Number, Option<Cost>)>,
    /// The lots, by the order they were added.
    order: BTreeMap<u64, LotKey>,
    next: u64,
    /// How many lots at cost each currency has.
    at_cost: FxHashMap<Currency, usize>,
}

impl GroupInventory {
    fn add(&mut self, currency: &Currency, cost: Option<&Cost>, number: Number) {
        #[cfg(test)]
        tests::WORK.with(|n| n.set(n.get() + 1));
        let key: LotKey = (currency.clone(), cost.cloned());
        let Some((slot, units, written)) = self.lots.get_mut(&key) else {
            if !number.is_zero() {
                if cost.is_some() {
                    *self.at_cost.entry(currency.clone()).or_default() += 1;
                }
                self.order.insert(self.next, key.clone());
                self.lots.insert(key, (self.next, number, cost.cloned()));
                self.next += 1;
            }
            return;
        };
        let sum = &*units + number;
        if sum.is_zero() {
            let slot = *slot;
            self.order.remove(&slot);
            self.lots.remove(&key);
            if let Some(count) = self.at_cost.get_mut(currency).filter(|_| cost.is_some()) {
                *count -= 1;
            }
        } else {
            *units = sum;
            written.clone_from(&key.1);
        }
    }

    /// How many lots at cost of `currency` it holds.
    fn lots_at_cost(&self, currency: &Currency) -> usize {
        #[cfg(test)]
        tests::WORK.with(|n| n.set(n.get() + 1));
        self.at_cost.get(currency).copied().unwrap_or_default()
    }

    /// Beancount's `str(Inventory)` of it, through the canonical renderer.
    fn render(&self) -> String {
        let positions: Vec<Position> = self
            .order
            .values()
            .filter_map(|key| {
                let (_, units, cost) = self.lots.get(key)?;
                #[cfg(test)]
                tests::WORK.with(|n| n.set(n.get() + 1));
                Some(Position {
                    units: Amount::new(units.clone(), &key.0),
                    cost: cost.clone(),
                })
            })
            .collect();
        rustledger_core::python_inventory_str(&positions)
    }
}

/// A `pad` known to a [`PadTracker`].
#[derive(Debug)]
struct TrackedPad {
    date: NaiveDate,
    target: Account,
    source_account: Account,
    /// The pad's index in the input.
    index: usize,
    /// Whether this pad inserted padding for at least one balance.
    used: bool,
}

/// What a pad group does for a balance.
enum PadAction {
    /// Nothing is padded: the group has no active pad open to the currency,
    /// or the assertion already holds. The currency is
    /// used up all the same.
    Compare,
    /// Pad this amount into the group's account, and its negation out of the
    /// active pad's source.
    Pad(Number),
}

impl PadTracker {
    /// A tracker with a group for each of `targets`, the accounts a `pad`
    /// names.
    fn new<'a>(targets: impl IntoIterator<Item = &'a Account>) -> Self {
        let mut tracker = Self::default();
        for target in targets {
            tracker.groups.entry(target.clone()).or_default();
        }
        tracker
    }

    /// A `pad` into `target` from `source_account`: the group's active pad
    /// from now on, with every currency open to padding again.
    fn add(&mut self, target: &Account, date: NaiveDate, source_account: Account, index: usize) {
        let group = self.groups.entry(target.clone()).or_default();
        group.active = Some(self.pads.len());
        group.padded_lots.clear();
        self.pads.push(TrackedPad {
            date,
            target: target.clone(),
            source_account,
            index,
            used: false,
        });
    }

    /// Whether any `pad` names a group, so postings have somewhere to go.
    fn tracks(&self) -> bool {
        !self.groups.is_empty()
    }

    /// Whether `account` falls in some group: it is a group's account or
    /// under one. Answered once per account.
    fn covers(&mut self, account: &Account) -> bool {
        if let Some(&covered) = self.covered.get(account) {
            return covered;
        }
        let covered = prefixes(account.as_str()).any(|prefix| self.groups.contains_key(prefix));
        self.covered.insert(account.clone(), covered);
        covered
    }

    /// Decide [`Self::ordered`] from `directives`: whether a posting under
    /// some group carries a cost, so a group can hold a lot at cost and
    /// report its inventory.
    fn order_if_costs<'a>(&mut self, directives: impl IntoIterator<Item = &'a Directive>) {
        self.ordered = self.tracks()
            && directives.into_iter().any(|d| match d {
                Directive::Transaction(txn) => txn
                    .postings
                    .iter()
                    .any(|p| p.cost.is_some() && self.covers(&p.account)),
                _ => false,
            });
    }

    /// Rank `account` if the walk has not met it yet. Only an account in a
    /// group is ranked: ranks are only compared within one group, and
    /// leaving the others out keeps the order of the rest.
    fn see(&mut self, account: &Account) {
        // A lookup first: most calls meet an account already ranked, and the
        // key clone is only for a new one.
        if !self.ranks.contains_key(account) && self.covers(account) {
            let next = self.ranks.len();
            self.ranks.insert(account.clone(), next);
        }
    }

    /// Rank the accounts `directive` names, in the order beancount's
    /// `realization.postings_by_account` registers them: an `open`,
    /// `close`, `balance`, `note` or `document` its account, a `pad` its
    /// account then its source, a `custom` its account values, and a
    /// transaction its postings' accounts as written. Only when the order
    /// can show ([`Self::ordered`]).
    fn see_directive(&mut self, directive: &Directive) {
        if !self.ordered {
            return;
        }
        match directive {
            Directive::Open(d) => self.see(&d.account),
            Directive::Close(d) => self.see(&d.account),
            Directive::Balance(d) => self.see(&d.account),
            Directive::Note(d) => self.see(&d.account),
            Directive::Document(d) => self.see(&d.account),
            Directive::Pad(d) => {
                self.see(&d.account);
                self.see(&d.source_account);
            }
            Directive::Custom(d) => {
                for value in &d.values {
                    if let rustledger_core::MetaValue::Account(account) = value {
                        self.see(account);
                    }
                }
            }
            Directive::Transaction(d) => {
                for posting in &d.postings {
                    self.see(&posting.account);
                }
            }
            _ => {}
        }
    }

    /// A transaction's real postings in some group, `(account, units,
    /// cost)`, entering the groups in account rank order, written order
    /// within an account, as beancount's stable sort leaves them (see
    /// [`Self::ranks`]). Sorted only when the order can show and two of
    /// them fall in one group: the order is only seen within a group.
    fn post_transaction(&mut self, postings: &mut [(&Account, &Amount, Option<Cost>)]) {
        if self.groups.is_empty() {
            return;
        }
        if self.ordered && postings.len() > 1 && self.share_a_group(postings) {
            postings.sort_by_key(|(account, _, _)| self.ranks.get(*account).copied());
        }
        for (account, units, cost) in postings.iter() {
            self.post(account, units, cost.as_ref());
        }
    }

    /// Whether two of `postings` fall in one group.
    fn share_a_group(&self, postings: &[(&Account, &Amount, Option<Cost>)]) -> bool {
        let mut seen: FxHashSet<&str> = FxHashSet::default();
        for (account, _, _) in postings {
            let groups =
                prefixes(account.as_str()).filter(|prefix| self.groups.contains_key(*prefix));
            for group in groups {
                if !seen.insert(group) {
                    return true;
                }
            }
        }
        false
    }

    /// A real posting of `units` (at `cost`, if any) to `account`: every
    /// group it falls in (the account's own and its ancestors') takes it.
    /// O(depth).
    fn post(&mut self, account: &Account, units: &Amount, cost: Option<&Cost>) {
        if self.groups.is_empty() {
            return;
        }
        for prefix in prefixes(account.as_str()) {
            if let Some(group) = self.groups.get_mut(prefix) {
                group.real.add(&units.currency, units.number.clone());
                group.held.add(&units.currency, cost, units.number.clone());
            }
        }
    }

    /// The groups a `balance` on `account` belongs to: its own account's and
    /// its ancestors', outermost first (beancount walks the groups in sorted
    /// order).
    fn groups_of(&self, account: &Account) -> Vec<Account> {
        if self.groups.is_empty() {
            return Vec::new();
        }
        prefixes(account.as_str())
            .filter_map(|prefix| self.groups.get_key_value(prefix).map(|(k, _)| k.clone()))
            .collect()
    }

    /// Apply the rule for the group of `group_account` to a `balance` of
    /// `asserted`.
    ///
    /// Returns what to do, and the active pad when the group can pad. When
    /// it pads a currency the group holds at cost, also beancount's "pad an
    /// entry with cost" for it, read from the group's inventory before the
    /// padding, as beancount checks it.
    fn balance(
        &mut self,
        group_account: &Account,
        asserted: &Amount,
    ) -> (PadAction, Option<(&TrackedPad, Option<PaddedAtCost>)>) {
        let Some(group) = self.groups.get_mut(group_account) else {
            return (PadAction::Compare, None);
        };
        let currency = &asserted.currency;
        // The currency is used up whatever comes of this balance.
        let fresh = group.padded_lots.insert(currency.clone());
        let Some(active) = group.active.filter(|_| fresh) else {
            return (PadAction::Compare, None);
        };
        let own_padding = group.padded.get(currency).cloned().unwrap_or_default();
        let mut at_cost = None;
        let difference = &asserted.number - (group.real.get(currency) + &own_padding);
        let action = if difference.is_zero() {
            PadAction::Compare
        } else {
            let padded = own_padding + &difference;
            let lots = group.held.lots_at_cost(currency);
            if lots > 0 {
                at_cost = Some(PaddedAtCost {
                    lots,
                    balance: group.held.render(),
                });
            }
            group.padded.insert(currency.clone(), padded);
            self.pads[active].used = true;
            PadAction::Pad(difference)
        };
        (action, Some((&self.pads[active], at_cost)))
    }

    /// The padding [`Self::balance`] planned landed: it joins the group's
    /// inventory, as beancount adds it to `pad_balance`.
    fn padded(&mut self, group_account: &Account, units: &Amount) {
        if let Some(group) = self.groups.get_mut(group_account) {
            group.held.add(&units.currency, None, units.number.clone());
        }
    }
}

/// The prefixes of `account` that can name a pad group: its ancestors,
/// outermost first, then the account itself.
fn prefixes(account: &str) -> impl Iterator<Item = &str> {
    account
        .match_indices(':')
        .map(|(at, _)| &account[..at])
        .chain(std::iter::once(account))
}

/// Beancount's "Attempt to pad an entry with cost" for one padding entry.
///
/// From `beancount/ops/pad.py`: the pad group held the padded currency at
/// cost when the padding was inserted. Beancount reports it once for each
/// such lot, and still pads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaddedAtCost {
    /// How many lots of the padded currency the group held at cost: one
    /// error each.
    pub lots: usize,
    /// What the group held before the padding (its real postings and its
    /// own earlier padding, beancount's `pad_balance`), printed as
    /// beancount prints an inventory.
    pub balance: String,
}

impl PaddedAtCost {
    /// The error message, as bean-check words it.
    #[must_use]
    pub fn message(&self) -> String {
        format!(
            "Attempt to pad an entry with cost for balance: {}",
            self.balance
        )
    }
}

/// The padding beancount inserts for a ledger, from [`plan_pads`].
///
/// This is the one pad computation. [`process_pads`] turns it into the
/// synthesized padding transactions the loader's balance view, BQL and the
/// reports read, and `rustledger-validate`'s balance check computes it over
/// its own stream and adds it to its booked inventories as its walk reaches
/// each `pad`, dated at the pad as beancount dates its padding entry. Given
/// the same stream the two pad the same amounts from the same pads at the
/// same place; what can still differ is the inventories each then compares
/// against, which the `pad_parity_test` drift guard in `rustledger-validate`
/// covers.
#[derive(Debug, Clone, Default)]
pub struct PadPlan {
    /// The padding to insert, in the order of the balances it satisfies.
    pub paddings: Vec<PlannedPadding>,
    /// The pads that inserted no padding (`Unused Pad entry`), in walk order.
    pub unused: Vec<UnusedPad>,
}

/// One padding entry of a [`PadPlan`]: `units` into `target`, their
/// negation out of `source`, dated at the pad, as beancount dates its
/// padding entry.
#[derive(Debug, Clone)]
pub struct PlannedPadding {
    /// The `pad` and the `balance` it satisfies.
    pub origin: PadOrigin,
    /// The pad's date.
    pub date: NaiveDate,
    /// The account padded: the pad's account. The balance is on it or on
    /// one of its sub-accounts.
    pub target: Account,
    /// The account the padding is taken from.
    pub source: Account,
    /// The padding, in the balance's currency.
    pub units: Amount,
    /// The balance's asserted amount.
    pub asserted: Amount,
    /// Beancount's "Attempt to pad an entry with cost" for this padding:
    /// `Some` when the pad group held the padded currency at cost.
    pub at_cost: Option<PaddedAtCost>,
}

/// A `pad` that inserted no padding.
#[derive(Debug, Clone)]
pub struct UnusedPad {
    /// Its index in the input.
    pub pad: usize,
    /// Its date.
    pub date: NaiveDate,
    /// Its target account.
    pub target: Account,
}

/// A directive's place in beancount's entry order.
///
/// Beancount sorts its entries with a stable sort on `(date, type, lineno)`
/// ([`rustledger_core::beancount_entry_sort_key`] reads [`Self::line`]), so
/// entries tied there keep the order they were parsed in: their file's
/// place in the load, then their place in the file. [`Self::file_rank`] is
/// that file's place.
///
/// The derived order compares the line first, then the file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourcePosition {
    /// The line in its file, whichever file that is, as beancount numbers
    /// it. A directive a plugin made has the line the plugin gave it
    /// (`auto_accounts` numbers its `open`s by the account's place in its
    /// sorted list), 0 when it gave none. A directive with no location has
    /// its place in the input.
    pub line: usize,
    /// Where its file comes in the load: 0 for a directive a plugin made
    /// (`auto_accounts` and `currency_accounts` put theirs ahead of the
    /// parsed entries, so they come first among ties) and for a directive
    /// with no location; 1 + its file's place in beancount's parse order
    /// for a source file's directive ([`Self::in_parsed_file`]).
    ///
    /// Beancount parses its files breadth first, the main file's includes
    /// before theirs; the loader reads them depth first, so a file's id is
    /// not its place. `rustledger_loader::SourceMap::parse_ranks` derives
    /// the place from the includes the loader recorded (#2936).
    pub file_rank: usize,
}

impl SourcePosition {
    /// The position at `line` of the file ranked `file_rank`.
    #[must_use]
    pub const fn new(line: usize, file_rank: usize) -> Self {
        Self { line, file_rank }
    }

    /// The position of the directive at `index` of an input with no
    /// locations: its place in the input stands for its line.
    #[must_use]
    pub const fn at_index(index: usize) -> Self {
        Self::new(index, 0)
    }

    /// The position of the directive at `line` of the source file that
    /// comes `parse_rank`th (from 0) in beancount's parse order, ranked after
    /// every directive a plugin made.
    #[must_use]
    pub const fn in_parsed_file(line: usize, parse_rank: usize) -> Self {
        Self::new(line, parse_rank.saturating_add(1))
    }

    /// The position of the directive at `line` of source file `file_id`,
    /// its id standing in for its place in the parse order: for a caller
    /// with no source map to rank the files by. The id is the place when
    /// no file includes another from an included file.
    #[must_use]
    pub const fn in_file(line: usize, file_id: u16) -> Self {
        Self::in_parsed_file(line, file_id as usize)
    }

    /// The position of a directive a plugin made at `line`.
    #[must_use]
    pub const fn from_plugin(line: usize) -> Self {
        Self::new(line, 0)
    }
}

/// Whether [`plan_pads`] reads the [`SourcePosition`]s it is given for
/// `directives`.
///
/// Only when a posting under a pad group carries a cost, so a group can
/// hold a lot at cost and an "Attempt to pad an entry with cost" can print
/// the entry order. Otherwise any positions do, and a caller can skip
/// looking them up (`SourcePosition::at_index`).
pub fn pad_plan_reads_positions<'a, I>(directives: I) -> bool
where
    I: IntoIterator<Item = &'a Directive>,
    I::IntoIter: Clone,
{
    let directives = directives.into_iter();
    let mut tracker = PadTracker::new(directives.clone().filter_map(|d| match d {
        Directive::Pad(pad) => Some(&pad.account),
        _ => None,
    }));
    tracker.order_if_costs(directives);
    tracker.ordered
}

/// Compute the padding for `sorted`, beancount's rule.
///
/// `sorted` must be in booking order ([`rustledger_core::booking_sort_key`]),
/// each directive with its index in the caller's input (the indices
/// [`PadOrigin`] and [`UnusedPad`] report) and its [`SourcePosition`].
///
/// Inventories track every account a posting names, opened or not, as
/// beancount's padding reads every posting: tracking only opened accounts
/// dropped an unopened target's own postings and padded it by the wrong
/// amount (#2896). They hold real postings only: each pad group counts its
/// own padding on top, and no other group's (the private `PadTracker`,
/// which is the rule).
///
/// The walk is the booking order; the order accounts are first met in,
/// which decides the order a transaction's postings enter a group, is
/// beancount's entry order instead (by the lines), as its
/// `realization.postings_by_account` meets them.
pub fn plan_pads<'a, I>(sorted: I) -> PadPlan
where
    I: IntoIterator<Item = (usize, &'a Directive, SourcePosition)>,
{
    let sorted: Vec<(usize, &Directive, SourcePosition)> = sorted.into_iter().collect();
    // A group for every account a `pad` names, before the walk, so each
    // group holds every posting under it from the first one, as beancount's
    // `pad_balance` does.
    let mut pads = PadTracker::new(sorted.iter().filter_map(|(_, d, _)| match d {
        Directive::Pad(pad) => Some(&pad.account),
        _ => None,
    }));
    // Rank the accounts in beancount's entry order, once, before the walk,
    // when the order can show: a group holds a lot at cost only if a posting
    // under it carries a cost, and only that lot's message prints the order.
    pads.order_if_costs(sorted.iter().map(|(_, d, _)| *d));
    if pads.ordered {
        let mut entry_order: Vec<&(usize, &Directive, SourcePosition)> = sorted.iter().collect();
        entry_order.sort_by_key(|(_, d, position)| {
            (
                rustledger_core::beancount_entry_sort_key(d, position.line),
                position.file_rank,
            )
        });
        for (_, directive, _) in entry_order {
            pads.see_directive(directive);
        }
    }
    let mut plan = PadPlan::default();

    for (index, directive, _) in sorted {
        match directive {
            Directive::Transaction(txn) => {
                let mut posted = Vec::new();
                for posting in &txn.postings {
                    if let Some(units) = posting.amount()
                        && pads.covers(&posting.account)
                    {
                        let position =
                            Position::from_posting(units, posting.cost.as_deref(), txn.date);
                        posted.push((&posting.account, units, position.cost));
                    }
                }
                pads.post_transaction(&mut posted);
            }

            Directive::Pad(pad) => {
                pads.add(&pad.account, pad.date, pad.source_account.clone(), index);
            }

            Directive::Balance(bal) => {
                // Every group the balance is in: its account's and its
                // ancestors'. Each measures its own account AND sub-accounts,
                // as the balance check sums them.
                for group in pads.groups_of(&bal.account) {
                    let (action, pad) = pads.balance(&group, &bal.amount);
                    let (difference, pad) = match (action, pad) {
                        (PadAction::Pad(difference), Some((pad, at_cost))) => (
                            difference,
                            (
                                pad.index,
                                pad.date,
                                pad.target.clone(),
                                pad.source_account.clone(),
                                at_cost,
                            ),
                        ),
                        _ => continue,
                    };
                    let (pad_index, pad_date, target, source, at_cost) = pad;
                    let currency = &bal.amount.currency;
                    let units = Amount::new(difference, currency);
                    pads.padded(&group, &units);
                    plan.paddings.push(PlannedPadding {
                        origin: PadOrigin {
                            pad: pad_index,
                            balance: index,
                        },
                        date: pad_date,
                        target,
                        source,
                        units,
                        asserted: (*bal.amount).clone(),
                        at_cost,
                    });
                }
            }

            _ => {}
        }
    }

    plan.unused = pads
        .pads
        .into_iter()
        .filter(|p| !p.used)
        .map(|p| UnusedPad {
            pad: p.index,
            date: p.date,
            target: p.target,
        })
        .collect();
    plan.unused.sort_by_key(|u| u.pad);
    plan
}

/// Process pad directives and generate synthetic transactions.
///
/// The padding is [`plan_pads`]'s, as a synthesized transaction per
/// padding entry, dated at the pad.
///
/// # Arguments
///
/// * `directives` - The directives to process. Order does not matter:
///   `process_pads` sorts a view of them by date internally before
///   applying pad math.
/// * `padding` controls whether the pad plugin runs. When disabled, the
///   result is empty: no padding, and no error, as beancount reports none.
///
/// # Returns
///
/// A `PadResult` containing:
/// - The synthetic padding transactions derived from the input
/// - Errors for unused pads and padding lots held at cost.
///
/// The input directives are NOT echoed back in the result; the caller
/// already owns them. To get the source merged with the synth
/// transactions, use [`merge_with_padding`].
///
/// `rustledger-validate` applies [`plan_pads`] output to its own booked
/// inventories in its walk, at the pad (see [`PadPlan`]).
///
/// # What the input's order promises
///
/// The padding (which pads pad, by how much, dated where) never depends on
/// the input's order. One thing in the errors does: the order of tied
/// positions in an "Attempt to pad an entry with cost" message follows the
/// order beancount first meets each account, which reads the line and the
/// file ([`SourcePosition`]). Here a directive's place in the input stands
/// for its position, which is right for one file's stream in source order
/// (a parse). A surface reporting those errors from a stream in booking
/// order (a loaded ledger, which puts a `pad` ahead of the same date's notes
/// and transactions), or from several files, passes the real positions
/// instead, through [`process_pads_at`], so it answers as the validator
/// does.
pub fn process_pads(directives: &[Directive], padding: Padding) -> PadResult {
    process_pads_by_ref(directives.iter(), padding)
}

/// [`process_pads`] over borrowed directives, each one's place in the
/// iteration standing for its position, as there.
///
/// For a caller whose directives are not a `&[Directive]`, such as
/// [`pad_view`], so it need not copy each one into a slice to compute the
/// padding.
pub fn process_pads_by_ref<'a>(
    directives: impl Iterator<Item = &'a Directive>,
    padding: Padding,
) -> PadResult {
    process_entries(
        directives
            .enumerate()
            .map(|(i, d)| (i, d, SourcePosition::at_index(i)))
            .collect(),
        padding,
    )
}

/// [`process_pads`] with each directive's [`SourcePosition`].
///
/// `positions` (each directive's place in beancount's entry order) runs
/// parallel to `directives`, for a
/// caller that reports these errors and keeps locations beside plain
/// directives (the WASM ledgers).
///
/// # Panics
///
/// When `positions` is not as long as `directives`: the caller's parallel
/// lists have come apart.
#[must_use]
pub fn process_pads_at(
    directives: &[Directive],
    positions: &[SourcePosition],
    padding: Padding,
) -> PadResult {
    assert_eq!(
        directives.len(),
        positions.len(),
        "process_pads_at: one position per directive"
    );
    process_entries(
        directives
            .iter()
            .zip(positions)
            .enumerate()
            .map(|(i, (d, position))| (i, d, *position))
            .collect(),
        padding,
    )
}

/// The one body of [`process_pads`] and [`process_pads_at`], and so of every
/// balance view ([`pad_view`]).
///
/// The one place [`Padding::is_inserted`] is read. When beancount's `pad`
/// plugin does not run, nothing is derived (no padding, and none of the
/// plugin's errors), so no view can pad a ledger that beancount does not
/// (#3239).
fn process_entries(
    mut sorted: Vec<(usize, &Directive, SourcePosition)>,
    padding: Padding,
) -> PadResult {
    if !padding.clone().is_inserted() {
        return PadResult::default();
    }
    let date_of: Vec<NaiveDate> = sorted.iter().map(|(_, d, _)| d.date()).collect();
    // Sort by the canonical booking key, not by date alone. Date-only left
    // same-date directives in source order, so a `pad` written above the
    // `balance` it targets was processed first and the balance consumed it --
    // synthesizing a padding transaction beancount does not (#2150). The key
    // puts Balance before Pad, so that balance is seen first and the pad ends
    // up with nothing to satisfy.
    sorted.sort_by_key(|(_, d, _)| rustledger_core::booking_sort_key(d));
    let plan = plan_pads(sorted);

    let mut padding_transactions = Vec::with_capacity(plan.paddings.len());
    let mut padding_origins = Vec::with_capacity(plan.paddings.len());
    for p in &plan.paddings {
        padding_transactions.push(create_padding_transaction(
            p.date,
            &p.target,
            &p.source,
            p.units.clone(),
            &p.asserted, // target balance for narration
        ));
        padding_origins.push(p.origin);
    }

    let mut errors = Vec::new();
    // Padding a currency held at cost, once per lot, at the balance, as
    // beancount reports it.
    for p in &plan.paddings {
        if let Some(at_cost) = &p.at_cost {
            let date = date_of[p.origin.balance];
            for _ in 0..at_cost.lots {
                errors.push(PadError::new(date, at_cost.message()).with_account(p.target.clone()));
            }
        }
    }
    // Unused pads (beancount's `Unused Pad entry`).
    errors.extend(plan.unused.into_iter().map(|u| {
        PadError::new(
            u.date,
            format!(
                "Pad directive for account {} has no corresponding balance assertion",
                u.target
            ),
        )
        .with_account(u.target)
    }));

    PadResult {
        padding_transactions,
        padding_origins,
        errors,
    }
}

/// Create a synthetic padding transaction.
///
/// The narration format matches Python beancount:
/// `(Padding inserted for Balance of {balance} for difference {difference})`
fn create_padding_transaction(
    date: NaiveDate,
    target_account: &str,
    source_account: &str,
    difference: Amount,
    balance: &Amount,
) -> Transaction {
    let narration = format!(
        "{prefix}{bal_num} {bal_cur} for difference {diff_num} {diff_cur})",
        prefix = SYNTH_PAD_NARRATION_PREFIX,
        bal_num = balance.number,
        bal_cur = balance.currency,
        diff_num = difference.number,
        diff_cur = difference.currency,
    );
    Transaction::new(date, &narration)
        .with_flag('P')
        .with_synthesized_posting(Posting::new(target_account, difference.clone()))
        .with_synthesized_posting(Posting::new(source_account, difference.neg()))
}

/// The balance view: `entries` with the padding transactions their `pad`s
/// insert merged in, in date order.
///
/// Every balance view is this function:
/// `Ledger::balance_view`, BQL, the reports, `lint`, the LSP, WASM and the
/// FFI, through the typed wrappers [`merge_with_padding`],
/// [`merge_with_padding_owned`], [`merge_with_padding_spanned`] and
/// `rustledger-ffi-wasi`'s `expand_pads`.
///
/// `padding` is the ledger's ([`Padding`]). When beancount's `pad` plugin
/// does not run for the ledger (`option "plugin_processing_mode" "raw"`
/// without `plugin "beancount.ops.pad"`, #3239) nothing is inserted and the
/// view is `entries` in date order, as beancount's views read such a ledger.
///
/// `directive` reads an entry's directive; `padding_entry` makes the entry
/// of a padding transaction from it and the entries of the `pad` it came
/// from and the `balance` it satisfies ([`PadOrigin`]), so an entry type
/// that carries more than the directive (a source location, a parallel
/// tag) locates it as it likes.
///
/// Keeps the original pad directives and adds the synthesized
/// transactions alongside them. Use this when downstream
/// consumers want both views: `Pad` directives for source-faithful queries
/// (e.g., BQL `WHERE type = 'pad'`) and the synth transactions for inventory
/// math.
///
/// # Sort ordering on date ties
///
/// Synth transactions carry the pad's date, not the balance's date. The
/// entries are sorted by date (stably), and each synth is placed by
/// `merge_padding_into_sorted`, the one placement rule.
///
/// A pad and the balance it targets on the SAME date produce no synth at
/// all. beancount checks a balance at the start of the day, so it is ordered
/// ahead of a same-date pad and consumes nothing; the pad is reported unused.
/// This doc previously called that pairing "legal in beancount" and required
/// the synth to precede the balance -- which is what produced a padding
/// transaction beancount does not, leaving the account richer by the
/// difference while our own validator called the pad unused (#2150).
///
/// # Errors are discarded
///
/// [`process_pads`] can emit `PadError`s (e.g., unused-pad warnings). A
/// view discards them by design: those diagnostics are the validator's
/// responsibility (`E2003`). If you need them, call [`process_pads`]
/// directly and inspect `result.errors`.
///
/// # Idempotent
///
/// Input that already contains synth pad transactions has been merged
/// before (e.g. an embedder queries entries it loaded via load-full, which
/// merges pads — rustledger#1712). Merging again would double-count pad
/// effects, because the original `Pad` directives survive and
/// [`process_pads`] re-applies them against an inventory that already holds
/// the prior synth, so such input is returned unchanged.
#[must_use]
pub fn pad_view<T>(
    entries: Vec<T>,
    padding: Padding,
    directive: impl Fn(&T) -> &Directive,
    mut padding_entry: impl FnMut(Transaction, &T, &T) -> T,
) -> Vec<T> {
    if entries
        .iter()
        .any(|e| matches!(directive(e), Directive::Transaction(t) if is_synthesized_pad(t)))
    {
        return entries;
    }

    // Padding only (a view discards errors), which never depends on the
    // input order, so each entry's place stands for its position. It reads
    // the directives where they are: copying each one into a
    // `Vec<Directive>` first, only to drop the copy here, was a second copy
    // of the whole ledger beside the merged output's.
    let result = process_pads_by_ref(entries.iter().map(&directive), padding);
    let synths: Vec<T> = result
        .padding_transactions
        .into_iter()
        .zip(result.padding_origins)
        .map(|(txn, origin)| padding_entry(txn, &entries[origin.pad], &entries[origin.balance]))
        .collect();

    let mut merged = entries;
    merged.sort_by_key(|e| directive(e).date());
    merge_padding_into_sorted(merged, synths, |e| directive(e).date())
}

/// [`pad_view`] over plain directives, copied.
#[must_use]
pub fn merge_with_padding(directives: &[Directive], padding: Padding) -> Vec<Directive> {
    merge_with_padding_owned(directives.to_vec(), padding)
}

/// [`pad_view`] over plain directives the caller owns, so it need not clone
/// them a second time just to reach the canonical view.
#[must_use]
pub fn merge_with_padding_owned(directives: Vec<Directive>, padding: Padding) -> Vec<Directive> {
    pad_view(
        directives,
        padding,
        |d| d,
        |txn, _, _| Directive::Transaction(txn),
    )
}

/// Merge synthesized padding transactions into an already date-sorted
/// directive stream, placing each one where it belongs.
///
/// The rule: each synth goes at the END of its date group -- after every
/// element of `sorted` dated on or before it, and before every element dated
/// after it. Synths sharing a date keep their relative order from `synths`.
///
/// That is what stops the synth displacing UNRELATED same-date directives.
/// Prepending it to the whole date group did that: on
/// `ledger2beancount/tests_balance-assertion.beancount` a 2019-01-29 pad for
/// `Assets:Test6` jumped ahead of an unrelated 2019-01-29 transaction for
/// `Assets:Test5`, and every running balance from that row on was 500.00 USD
/// out relative to bean-query.
///
/// # No same-date-Balance special case
///
/// The placement rule used to put a synth at the index of the first same-date
/// `Balance`, ahead of a balance sharing the pad's date. Such a pad no longer
/// synthesizes at all -- the balance is checked first, so the pad is unused
/// (#2150) -- which left the arm firing only for an UNRELATED same-date
/// balance, where it put the synth ahead of the whole date group and
/// contradicted the Balance-before-Pad order the same change established
/// (#2188).
///
/// A pad serving a LATER balance still precedes it, by date alone; no special
/// case is needed for that, which
/// `test_merge_with_padding_earlier_pad_still_synthesizes_before_balance`
/// pins.
///
/// # Where this still differs from bean-query
///
/// Verified against beancount 3.2.3. With a pad, an unrelated same-date
/// balance, and the target balance later, both tools now order the date group
/// `balance, pad, transaction`.
///
/// They part company when the pad's date also carries a `note`, `price` or
/// `close`. beancount sorts by `(date, type_priority, lineno)` with
/// Transaction, Pad, Note and Price sharing priority 0, so the synth lands
/// next to its `pad` by line number:
///
/// ```text
/// bean-query   balance pad transaction note price close
/// rustledger   balance pad note price close transaction
/// ```
///
/// This is the general type-grouping difference of #2149, not a pad-specific
/// rule, and it is cosmetic: notes, prices and closes carry no postings, so
/// no balance moves. Placing the synth next to its pad instead would fix the
/// cosmetic case and break the load-bearing one -- our type sort puts Pad
/// before Transaction, so the synth would jump ahead of an unrelated same-date
/// transaction and shift every running balance after it, which is exactly the
/// regression described above.
///
/// This is the single source of truth for pad placement, including the loader’s
/// precomputed accounting adjustments. It is generic because the views have three element
/// types: `Directive`, [`Spanned<Directive>`], and `rustledger-ffi-wasi`'s
/// `(Directive, tag)` pairs. Each once open-coded the rule, and two of the
/// copies were still prepending when it last changed; all now reach it
/// through [`pad_view`], which also holds the [`Padding`] gate.
///
/// # Cost
///
/// One pass over `sorted` plus an `O(k log k)` stable sort of the k synths by
/// date; `date_of` is called at most 2(n + k) times in total (a debug build
/// adds the `is_sorted_by_key` check on `sorted`). This replaced a
/// one-at-a-time insert of each synth at a scanned index, `O(n x k)`, which
/// made `report balances` and BQL quadratic on a ledger with a pad per
/// account: 40,000 padded accounts took about 35 s (#2904).
///
/// The result is the order that one-at-a-time insertion produced. A synth
/// inserted at the end of its date group lands after every original and every
/// earlier-inserted synth dated on or before it, and ahead of everything
/// later. That is the stable date order of the synths, each emitted just
/// before the first original dated strictly after it. The test
/// `test_merge_padding_into_sorted_matches_one_by_one_insert` pins the
/// equivalence against the old algorithm.
#[must_use]
pub fn merge_padding_into_sorted<T, F>(sorted: Vec<T>, mut synths: Vec<T>, date_of: F) -> Vec<T>
where
    F: Fn(&T) -> NaiveDate,
{
    debug_assert!(
        sorted.is_sorted_by_key(&date_of),
        "merge_padding_into_sorted requires a date-sorted stream",
    );
    if synths.is_empty() {
        return sorted;
    }
    // Stable (ties keep their order from `synths`), one key call per synth.
    synths.sort_by_cached_key(&date_of);

    let mut merged = Vec::with_capacity(sorted.len() + synths.len());
    let mut synths = synths.into_iter().peekable();
    for item in sorted {
        let date = date_of(&item);
        // Strictly earlier: on a date tie the original comes first, which is
        // what puts the synth at the END of its date group.
        while let Some(synth) = synths.next_if(|s| date_of(s) < date) {
            merged.push(synth);
        }
        merged.push(item);
    }
    merged.extend(synths);
    merged
}

/// [`pad_view`] over located directives, copied.
///
/// Each directive keeps its [`Spanned`] wrapper so downstream consumers
/// (e.g. BQL's `filename`/`lineno` columns) can resolve real source
/// locations. A pad-synthesized transaction is located where beancount
/// locates it (#2825): the transaction at its `pad` directive (beancount
/// copies the pad's metadata onto the entry, so `#entries` reports the pad's
/// line) and each of its postings at the `balance` assertion it satisfies
/// (bean-query's postings table reports that line). Both come from
/// [`PadResult::padding_origins`].
#[must_use]
pub fn merge_with_padding_spanned(
    directives: &[Spanned<Directive>],
    padding: Padding,
) -> Vec<Spanned<Directive>> {
    pad_view(
        directives.to_vec(),
        padding,
        |s| &s.value,
        |mut txn, pad, balance| {
            for posting in &mut txn.postings {
                posting.span = balance.span;
                posting.file_id = balance.file_id;
            }
            Spanned {
                value: Directive::Transaction(txn),
                span: pad.span,
                file_id: pad.file_id,
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustledger_core::dec;
    use rustledger_core::{Balance, Open, Pad};

    std::thread_local! {
        /// Units of work the pad computation did on this thread: a pad
        /// group a posting updates (`PadTracker::post`) and a position the
        /// "pad an entry with cost" message prints (`GroupInventory::render`).
        /// The guards below bound it linearly; a subtree walk or an
        /// inventory copy per balance makes it quadratic.
        pub(super) static WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The work `process_pads` does on `directives`, with its result.
    fn work(directives: &[Directive]) -> (PadResult, usize) {
        WORK.with(|c| c.set(0));
        let result = process_pads(directives, Padding::DEFAULT);
        (result, WORK.with(std::cell::Cell::get))
    }

    /// `n` sub-accounts of `Assets:P`, each given `postings(i)`, then a
    /// daily `pad Assets:P` before a balance on each sub-account, each a
    /// different amount of `currency` so every one pads.
    fn parent_pad_loop(
        n: u32,
        currency: &str,
        mut postings: impl FnMut(u32, &str) -> Vec<Directive>,
    ) -> Vec<Directive> {
        let mut directives = vec![Directive::Open(Open::new(date(2024, 1, 1), "Equity:O"))];
        for i in 0..n {
            directives.extend(postings(i, &format!("Assets:P:C{i:05}")));
        }
        let mut day = date(2024, 1, 2);
        for i in 0..n {
            let account = format!("Assets:P:C{i:05}");
            day = day.tomorrow().expect("in range");
            directives.push(Directive::Pad(Pad::new(day, "Assets:P", "Equity:O")));
            day = day.tomorrow().expect("in range");
            directives.push(Directive::Balance(Balance::new(
                day,
                &account,
                Amount::new(Number::from(i + 2), currency),
            )));
        }
        directives
    }

    /// The entry order is built only where it can show (#2901): with no
    /// posting at cost under a group, no account is ranked; with one, only
    /// the accounts in a group are, in the order they were met.
    #[test]
    fn test_pad_tracker_ranks_only_when_a_group_holds_a_cost() {
        let target = Account::from("Assets:A");
        let plain = [
            moved("Assets:A:X", dec!(1), "XXX", None),
            moved("Assets:Z", dec!(1), "ZZZ", Some(dec!(2))),
        ];
        let mut tracker = PadTracker::new([&target]);
        tracker.order_if_costs(&plain);
        for d in &plain {
            tracker.see_directive(d);
        }
        assert!(!tracker.ordered, "a cost outside every group cannot show");
        assert!(tracker.ranks.is_empty());

        let costed = [
            moved("Assets:Z", dec!(1), "ZZZ", None),
            moved("Assets:A:Y", dec!(1), "YYY", Some(dec!(2))),
            moved("Assets:A:X", dec!(1), "XXX", None),
        ];
        let mut tracker = PadTracker::new([&target]);
        tracker.order_if_costs(&costed);
        for d in &costed {
            tracker.see_directive(d);
        }
        assert!(tracker.ordered);
        let mut ranked: Vec<(&str, usize)> = tracker
            .ranks
            .iter()
            .map(|(a, r)| (a.as_str(), *r))
            .collect();
        ranked.sort_by_key(|(_, r)| *r);
        assert_eq!(ranked, [("Assets:A:Y", 0), ("Assets:A:X", 1)]);
    }

    /// A transaction moving `units` of `currency` into `account`, at a
    /// per-unit `cost` in USD dated 2024-01-01 when given, from `Equity:O`.
    fn moved(account: &str, units: Number, currency: &str, cost: Option<Number>) -> Directive {
        let mut posting = Posting::new(account, Amount::new(units.clone(), currency));
        if let Some(cost) = cost {
            posting = posting.with_cost(
                rustledger_core::CostSpec::empty()
                    .with_number(rustledger_core::CostNumber::PerUnit { value: cost })
                    .with_currency("USD")
                    .with_date(date(2024, 1, 1)),
            );
        }
        Directive::Transaction(
            Transaction::new(date(2024, 1, 1), "t")
                .with_synthesized_posting(posting)
                .with_synthesized_posting(Posting::new("Equity:O", Amount::new(-units, currency))),
        )
    }

    /// Each posting updates only the pad groups it falls in: `n` accounts
    /// each holding a transaction, a pad and a balance do `n` units of
    /// work. A subtree sum per balance over a scan of every account made
    /// `rledger check` quadratic (40k such accounts took 46 s).
    #[test]
    fn test_plan_pads_sums_each_balance_over_its_subtree_only() {
        let n = 2_000;
        let mut directives = vec![Directive::Open(Open::new(date(2024, 1, 1), "Equity:O"))];
        for i in 0..n {
            let account = format!("Assets:A{i:05}");
            directives.push(moved(&account, dec!(1), "USD", None));
            directives.push(Directive::Pad(Pad::new(
                date(2024, 1, 3),
                &account,
                "Equity:O",
            )));
            directives.push(balance(date(2024, 1, 5), &account, dec!(10)));
        }
        let (result, work) = work(&directives);
        assert_eq!(result.padding_transactions.len(), n);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            work,
            3 * n,
            "per posting one inventory add; per padding one lot check and one add"
        );
    }

    /// Scenario A of the #2920 review: a parent pad with a balance on each
    /// of `n` sub-accounts does one group update per posting, where summing
    /// the subtree at every balance was quadratic (10k: 3 s against main's
    /// 0.36 s).
    #[test]
    fn test_plan_pads_parent_pad_stays_linear() {
        let n = 400;
        let directives = parent_pad_loop(n, "USD", |_, account| {
            vec![moved(account, dec!(1.00), "USD", None)]
        });
        let (result, work) = work(&directives);
        assert_eq!(result.padding_transactions.len(), n as usize);
        assert_eq!(
            work,
            3 * n as usize,
            "per posting one inventory add; per padding one lot check and one add"
        );
    }

    /// Large parent totals do not trigger repeated scans of the subtree.
    #[test]
    fn test_plan_pads_overflowed_group_total_stays_linear() {
        let n = 300;
        let big = dec!(50000000000000000000000000000);
        let mut directives = parent_pad_loop(n, "USD", |_, account| {
            vec![moved(account, dec!(1.00), "USD", None)]
        });
        directives.push(moved("Assets:P:X1", big.clone(), "USD", None));
        directives.push(moved("Assets:P:X2", big, "USD", None));
        let (result, work) = work(&directives);
        // All balances are padded exactly, including the parent at 1e29.
        assert_eq!(result.padding_transactions.len(), n as usize);
        assert_eq!(work, 3 * n as usize + 2);
    }

    /// Stricter than Python, on purpose (see `RunningTotals`): the parent's
    /// total passes through `100000000000000000000000000001`, which
    /// beancount's 28-digit context rounds, and comes back to
    /// `50000000000000000000000000001`, which a balance then asserts.
    /// Beancount pads the rounded-away 1; this keeps the total exact and
    /// pads nothing.
    #[test]
    fn test_plan_pads_keeps_an_overflowed_total_exact() {
        let big = dec!(50000000000000000000000000000);
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:O")),
            moved("Assets:P:X1", big.clone(), "USD", None),
            moved("Assets:P:X2", big.clone() + dec!(1), "USD", None),
            moved("Assets:P:X1", -big.clone(), "USD", None),
            Directive::Pad(Pad::new(date(2024, 1, 2), "Assets:P", "Equity:O")),
            balance(date(2024, 1, 3), "Assets:P", big + dec!(1)),
        ];
        let result = process_pads(&directives, Padding::DEFAULT);
        assert!(
            result.padding_transactions.is_empty(),
            "{:?}",
            result.padding_transactions
        );
    }

    /// Scenario F2: every sub-account buys a lot at cost and sells it. The
    /// group's inventory drops each lot as it nets to zero, so nothing is
    /// reported and nothing is printed: no work beyond the postings (15.2 s
    /// at 20k when every balance read every account that ever held a lot).
    #[test]
    fn test_plan_pads_sold_lots_stay_linear() {
        let n = 300;
        let directives = parent_pad_loop(n, "STK", |_, account| {
            vec![
                moved(account, dec!(1.00), "STK", None),
                moved(account, dec!(1), "STK", Some(dec!(10.00))),
                moved(account, dec!(-1), "STK", Some(dec!(10.00))),
            ]
        });
        let (result, work) = work(&directives);
        assert_eq!(result.padding_transactions.len(), n as usize);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            work,
            5 * n as usize,
            "three inventory adds per sub-account; per padding one lot check and one add"
        );
    }

    /// Scenario F: the lots are kept. They are one lot (the same cost and
    /// date), so each padding prints a two-position inventory: linear (5.76
    /// s at 5k when every balance read every account holding a lot).
    #[test]
    fn test_plan_pads_kept_lots_stay_linear() {
        let n = 300;
        let directives = parent_pad_loop(n, "STK", |_, account| {
            vec![
                moved(account, dec!(1.00), "STK", None),
                moved(account, dec!(1), "STK", Some(dec!(10.00))),
            ]
        });
        let (result, work) = work(&directives);
        assert_eq!(result.padding_transactions.len(), n as usize);
        assert_eq!(result.errors.len(), n as usize, "one lot at cost each time");
        assert!(
            work <= 6 * n as usize,
            "two adds per sub-account; per padding a lot check, one add and a two-position print; got {work}"
        );
    }

    /// Scenario H, and the plan-side gate: lots at cost outside the group,
    /// in other currencies and in the padded one, are not the group's. No
    /// error, nothing printed, no work for them (3.1 s at 5k when the
    /// message walked every currency at cost in the ledger).
    #[test]
    fn test_plan_pads_lots_outside_the_group_cost_nothing() {
        let n = 300;
        let mut directives = parent_pad_loop(n, "STK", |_, account| {
            vec![moved(account, dec!(1.00), "STK", None)]
        });
        directives.push(moved("Assets:Broker", dec!(1), "STK", Some(dec!(10.00))));
        for k in 0..n {
            directives.push(moved(
                "Assets:Broker",
                dec!(1),
                &format!("K{k:04}X"),
                Some(dec!(10.00)),
            ));
        }
        let (result, work) = work(&directives);
        assert_eq!(result.padding_transactions.len(), n as usize);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            work,
            3 * n as usize,
            "only the group's own postings, a lot check and an add per padding"
        );
        let mut sorted: Vec<(usize, &Directive, SourcePosition)> = directives
            .iter()
            .enumerate()
            .map(|(i, d)| (i, d, SourcePosition::at_index(i)))
            .collect();
        sorted.sort_by_key(|(_, d, _)| rustledger_core::booking_sort_key(d));
        let plan = plan_pads(sorted);
        assert!(
            plan.paddings.iter().all(|p| p.at_cost.is_none()),
            "no lot at cost under Assets:P"
        );
    }

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        rustledger_core::naive_date(year, month, day).unwrap()
    }

    #[test]
    fn test_process_pads_basic() {
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Pad(Pad::new(date(2024, 1, 1), "Assets:Bank", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 1, 2),
                "Assets:Bank",
                Amount::new(dec!(1000.00), "USD"),
            )),
        ];

        let result = process_pads(&directives, Padding::DEFAULT);

        assert!(result.errors.is_empty());
        assert_eq!(result.padding_transactions.len(), 1);

        let txn = &result.padding_transactions[0];
        assert_eq!(txn.date, date(2024, 1, 1));
        assert_eq!(txn.postings.len(), 2);

        // Check target posting
        assert_eq!(txn.postings[0].account, "Assets:Bank");
        assert_eq!(
            txn.postings[0].amount(),
            Some(&Amount::new(dec!(1000.00), "USD"))
        );

        // Check source posting
        assert_eq!(txn.postings[1].account, "Equity:Opening");
        assert_eq!(
            txn.postings[1].amount(),
            Some(&Amount::new(dec!(-1000.00), "USD"))
        );
    }

    #[test]
    fn test_process_pads_with_existing_balance() {
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Open(Open::new(date(2024, 1, 1), "Income:Salary")),
            Directive::Transaction(
                Transaction::new(date(2024, 1, 5), "Deposit")
                    .with_synthesized_posting(Posting::new(
                        "Assets:Bank",
                        Amount::new(dec!(500.00), "USD"),
                    ))
                    .with_synthesized_posting(Posting::new(
                        "Income:Salary",
                        Amount::new(dec!(-500.00), "USD"),
                    )),
            ),
            Directive::Pad(Pad::new(date(2024, 1, 10), "Assets:Bank", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 1, 15),
                "Assets:Bank",
                Amount::new(dec!(1000.00), "USD"),
            )),
        ];

        let result = process_pads(&directives, Padding::DEFAULT);

        assert!(result.errors.is_empty());
        assert_eq!(result.padding_transactions.len(), 1);

        let txn = &result.padding_transactions[0];
        // Should pad 500.00 (1000 target - 500 existing)
        assert_eq!(
            txn.postings[0].amount(),
            Some(&Amount::new(dec!(500.00), "USD"))
        );
    }

    #[test]
    fn test_process_pads_sums_subaccounts_for_nonleaf_target() {
        // A pad targeting a NON-LEAF account must measure the current balance the
        // same way the balance assertion does — summing the account AND its
        // sub-accounts (beancount semantic, verified against bean-check). Here the
        // balance lives entirely in the sub-account `Assets:Bank:Checking`, so the
        // pad to `Assets:Bank` must be 100 - 50 = 50, NOT 100 (the old leaf-only
        // bug, which then tripped the sub-account-summing Late validator).
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank:Checking")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Open(Open::new(date(2024, 1, 1), "Income:Salary")),
            Directive::Transaction(
                Transaction::new(date(2024, 1, 5), "Deposit into sub-account")
                    .with_synthesized_posting(Posting::new(
                        "Assets:Bank:Checking",
                        Amount::new(dec!(50.00), "USD"),
                    ))
                    .with_synthesized_posting(Posting::new(
                        "Income:Salary",
                        Amount::new(dec!(-50.00), "USD"),
                    )),
            ),
            Directive::Pad(Pad::new(date(2024, 1, 10), "Assets:Bank", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 1, 15),
                "Assets:Bank",
                Amount::new(dec!(100.00), "USD"),
            )),
        ];

        let result = process_pads(&directives, Padding::DEFAULT);

        assert!(result.errors.is_empty());
        assert_eq!(result.padding_transactions.len(), 1);
        // 100 target - 50 already held in the sub-account = 50.
        assert_eq!(
            result.padding_transactions[0].postings[0].amount(),
            Some(&Amount::new(dec!(50.00), "USD")),
            "pad on a non-leaf account must sum sub-accounts (was leaf-only)"
        );
    }

    #[test]
    fn test_process_pads_negative_adjustment() {
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Open(Open::new(date(2024, 1, 1), "Income:Salary")),
            Directive::Transaction(
                Transaction::new(date(2024, 1, 5), "Big deposit")
                    .with_synthesized_posting(Posting::new(
                        "Assets:Bank",
                        Amount::new(dec!(2000.00), "USD"),
                    ))
                    .with_synthesized_posting(Posting::new(
                        "Income:Salary",
                        Amount::new(dec!(-2000.00), "USD"),
                    )),
            ),
            Directive::Pad(Pad::new(date(2024, 1, 10), "Assets:Bank", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 1, 15),
                "Assets:Bank",
                Amount::new(dec!(1000.00), "USD"),
            )),
        ];

        let result = process_pads(&directives, Padding::DEFAULT);

        assert!(result.errors.is_empty());
        assert_eq!(result.padding_transactions.len(), 1);

        let txn = &result.padding_transactions[0];
        // Should pad -1000.00 (1000 target - 2000 existing)
        assert_eq!(
            txn.postings[0].amount(),
            Some(&Amount::new(dec!(-1000.00), "USD"))
        );
    }

    #[test]
    fn test_process_pads_no_difference() {
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Open(Open::new(date(2024, 1, 1), "Income:Salary")),
            Directive::Transaction(
                Transaction::new(date(2024, 1, 5), "Exact deposit")
                    .with_synthesized_posting(Posting::new(
                        "Assets:Bank",
                        Amount::new(dec!(1000.00), "USD"),
                    ))
                    .with_synthesized_posting(Posting::new(
                        "Income:Salary",
                        Amount::new(dec!(-1000.00), "USD"),
                    )),
            ),
            Directive::Pad(Pad::new(date(2024, 1, 10), "Assets:Bank", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 1, 15),
                "Assets:Bank",
                Amount::new(dec!(1000.00), "USD"),
            )),
        ];

        let result = process_pads(&directives, Padding::DEFAULT);

        // No padding transaction needed when balance already matches, so the
        // pad is unused, as bean-check reports it (`Unused Pad entry`).
        assert!(result.padding_transactions.is_empty());
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        assert!(
            result.errors[0]
                .message
                .contains("no corresponding balance")
        );
    }

    #[test]
    fn test_process_pads_unused_pad() {
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            // Pad without balance assertion
            Directive::Pad(Pad::new(date(2024, 1, 1), "Assets:Bank", "Equity:Opening")),
        ];

        let result = process_pads(&directives, Padding::DEFAULT);

        assert_eq!(result.errors.len(), 1);
        assert!(
            result.errors[0]
                .message
                .contains("no corresponding balance")
        );
    }

    /// A transaction moving `number` USD from `Assets:B` into `account`.
    fn transfer(on: NaiveDate, account: &str, number: Number) -> Directive {
        Directive::Transaction(
            Transaction::new(on, "t")
                .with_synthesized_posting(Posting::new(account, Amount::new(number.clone(), "USD")))
                .with_synthesized_posting(Posting::new("Assets:B", Amount::new(-number, "USD"))),
        )
    }

    fn balance(on: NaiveDate, account: &str, number: Number) -> Directive {
        Directive::Balance(Balance::new(on, account, Amount::new(number, "USD")))
    }

    /// The padding amounts `process_pads` synthesizes into `Assets:A`, and its
    /// unused-pad count.
    fn padding_and_unused(directives: &[Directive]) -> (Vec<Number>, usize) {
        let result = process_pads(directives, Padding::DEFAULT);
        let amounts = result
            .padding_transactions
            .iter()
            .map(|t| {
                let p = &t.postings[0];
                assert_eq!(p.account.as_str(), "Assets:A");
                p.amount().expect("padding has units").number.clone()
            })
            .collect();
        let unused = result
            .errors
            .iter()
            .filter(|e| e.message.contains("no corresponding balance"))
            .count();
        assert_eq!(unused, result.errors.len(), "{:?}", result.errors);
        (amounts, unused)
    }

    /// An unopened target's own postings count, as beancount's padding reads
    /// every posting: bean-query 3.2.3 shows target 100, source -130 (#2896).
    /// Opened later or never, the same.
    #[test]
    fn test_process_pads_counts_an_unopened_targets_postings() {
        for open in [None, Some(date(2024, 2, 1))] {
            let mut directives = vec![
                Directive::Open(Open::new(date(2024, 1, 1), "Equity:O")),
                Directive::Open(Open::new(date(2024, 1, 1), "Assets:B")),
                Directive::Pad(Pad::new(date(2024, 1, 2), "Assets:A", "Equity:O")),
                transfer(date(2024, 1, 3), "Assets:A", dec!(-30)),
                balance(date(2024, 1, 5), "Assets:A", dec!(100)),
            ];
            directives.extend(open.map(|d| Directive::Open(Open::new(d, "Assets:A"))));
            assert_eq!(
                padding_and_unused(&directives),
                (vec![dec!(130)], 0),
                "{open:?}"
            );
        }
    }

    /// An unopened target whose postings already reach the balance is not
    /// padded, and the pad is unused, as bean-check 3.2.3 reports (#2896).
    #[test]
    fn test_process_pads_does_not_pad_a_satisfied_unopened_target() {
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:O")),
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:B")),
            Directive::Pad(Pad::new(date(2024, 1, 2), "Assets:A", "Equity:O")),
            transfer(date(2024, 1, 3), "Assets:A", dec!(100)),
            balance(date(2024, 1, 5), "Assets:A", dec!(100)),
        ];
        assert_eq!(padding_and_unused(&directives), (vec![], 1));
    }

    /// A balance with a zero difference uses up the pad's currency: the next
    /// balance in it is not padded, and the pad is unused (bean-check 3.2.3:
    /// `Unused Pad entry`, then `Balance failed` on the second balance).
    #[test]
    fn test_process_pads_zero_difference_uses_up_the_currency() {
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:O")),
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:A")),
            Directive::Pad(Pad::new(date(2024, 1, 2), "Assets:A", "Equity:O")),
            balance(date(2024, 1, 3), "Assets:A", dec!(0)),
            balance(date(2024, 1, 5), "Assets:A", dec!(10)),
        ];
        assert_eq!(padding_and_unused(&directives), (vec![], 1));
    }

    /// A pad superseded by a later one is never used, and is unused; the
    /// later one pads once (bean-check 3.2.3: `Unused Pad entry` on the first
    /// pad, `Balance failed` on the second balance).
    #[test]
    fn test_process_pads_superseded_pad_is_unused() {
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:O")),
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:A")),
            Directive::Pad(Pad::new(date(2024, 1, 9), "Assets:A", "Equity:O")),
            Directive::Pad(Pad::new(date(2024, 1, 10), "Assets:A", "Equity:O")),
            balance(date(2024, 1, 11), "Assets:A", dec!(100)),
            balance(date(2024, 1, 12), "Assets:A", dec!(200)),
        ];
        let result = process_pads(&directives, Padding::DEFAULT);
        assert_eq!(result.padding_origins.len(), 1);
        assert_eq!(result.padding_origins[0].pad, 3, "the later pad pads");
        assert_eq!(padding_and_unused(&directives), (vec![dec!(100)], 1));
    }

    #[test]
    fn test_merge_with_padding() {
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Pad(Pad::new(date(2024, 1, 1), "Assets:Bank", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 1, 2),
                "Assets:Bank",
                Amount::new(dec!(1000.00), "USD"),
            )),
        ];

        let merged = merge_with_padding(&directives, Padding::DEFAULT);

        // Should have: 2 opens + 1 pad + 1 balance + 1 synthetic = 5
        assert_eq!(merged.len(), 5);

        // Pad should still be there
        let has_pad = merged.iter().any(|d| matches!(d, Directive::Pad(_)));
        assert!(has_pad, "Pad should be preserved");

        // Should also have the synthetic transaction
        let txn_count = merged
            .iter()
            .filter(|d| matches!(d, Directive::Transaction(_)))
            .count();
        assert_eq!(txn_count, 1);
    }

    /// When beancount's `pad` plugin does not run (raw mode, #3239) no view
    /// pads and the computation reports nothing, as bean-query 3.2.3 shows a
    /// raw ledger's pads: the view is the directives in date order.
    #[test]
    fn test_pad_view_inserts_nothing_when_the_pad_plugin_does_not_run() {
        let directives = vec![
            Directive::Balance(Balance::new(
                date(2024, 1, 3),
                "Assets:Bank",
                Amount::new(dec!(10), "USD"),
            )),
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Pad(Pad::new(date(2024, 1, 2), "Assets:Bank", "Equity:Opening")),
            // Unused: reported when the plugin runs.
            Directive::Pad(Pad::new(date(2024, 1, 5), "Assets:Bank", "Equity:Opening")),
        ];
        let raw = Padding::new(false);
        let result = process_pads(&directives, raw.clone());
        assert!(result.padding_transactions.is_empty());
        assert!(result.padding_origins.is_empty());
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let positions: Vec<SourcePosition> = (0..directives.len())
            .map(SourcePosition::at_index)
            .collect();
        assert!(
            process_pads_at(&directives, &positions, raw.clone())
                .errors
                .is_empty()
        );

        let mut sorted = directives.clone();
        sorted.sort_by_key(Directive::date);
        assert_eq!(merge_with_padding(&directives, raw.clone()), sorted);
        let spanned: Vec<Spanned<Directive>> = directives
            .iter()
            .cloned()
            .map(Spanned::synthesized)
            .collect();
        let view: Vec<Directive> = merge_with_padding_spanned(&spanned, raw)
            .into_iter()
            .map(|s| s.value)
            .collect();
        assert_eq!(view, sorted);

        // The default mode pads, and reports the unused pad.
        assert_eq!(
            merge_with_padding(&directives, Padding::DEFAULT).len(),
            directives.len() + 1
        );
        assert_eq!(process_pads(&directives, Padding::DEFAULT).errors.len(), 1);
    }

    #[test]
    fn test_is_synthesized_pad_recognizes_synth() {
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Pad(Pad::new(date(2024, 1, 1), "Assets:Bank", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 1, 2),
                "Assets:Bank",
                Amount::new(dec!(1000), "USD"),
            )),
        ];
        let result = process_pads(&directives, Padding::DEFAULT);
        let synth = result.padding_transactions.into_iter().next().unwrap();
        assert!(
            is_synthesized_pad(&synth),
            "synth pad transaction must be detected by is_synthesized_pad",
        );
    }

    #[test]
    fn test_is_synthesized_pad_rejects_user_p_flag() {
        // A user-written `P`-flag transaction with arbitrary narration
        // must NOT be classified as a synth pad. `P` is a valid user
        // flag in beancount; bare flag-checking would conflate them.
        let user_p = Transaction::new(date(2024, 1, 1), "user-authored P-flag txn")
            .with_flag('P')
            .with_synthesized_posting(Posting::new("Assets:Bank", Amount::new(dec!(100), "USD")));
        assert!(
            !is_synthesized_pad(&user_p),
            "user-written P-flag transaction must not be classified as synth",
        );
    }

    #[test]
    fn test_merge_with_padding_synth_does_not_displace_unrelated_same_date_entry() {
        // A pad whose balance lands on a LATER date must not jump ahead of an
        // unrelated transaction sharing the pad's date. Prepending synths to
        // the whole date group did exactly that, and every running balance
        // from that row on was off by the padding amount.
        //
        // The synth belongs at the END of its date group, which is where
        // bean-query puts it relative to same-date transactions.
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Other")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            // Unrelated transaction, same date as the pad below.
            Directive::Transaction(
                Transaction::new(date(2024, 1, 2), "unrelated")
                    .with_synthesized_posting(Posting::new(
                        "Assets:Other",
                        Amount::new(dec!(10), "USD"),
                    ))
                    .with_synthesized_posting(Posting::new(
                        "Equity:Opening",
                        Amount::new(dec!(-10), "USD"),
                    )),
            ),
            Directive::Pad(Pad::new(date(2024, 1, 2), "Assets:Bank", "Equity:Opening")),
            // Balance is on a LATER date, so there is no same-date Balance.
            Directive::Balance(Balance::new(
                date(2024, 1, 3),
                "Assets:Bank",
                Amount::new(dec!(1000), "USD"),
            )),
        ];

        let merged = merge_with_padding(&directives, Padding::DEFAULT);

        let synth_idx = merged
            .iter()
            .position(|d| matches!(d, Directive::Transaction(t) if is_synthesized_pad(t)))
            .expect("synth present");
        let unrelated_idx = merged
            .iter()
            .position(
                |d| matches!(d, Directive::Transaction(t) if t.narration.as_ref() == "unrelated"),
            )
            .expect("unrelated txn present");
        assert!(
            unrelated_idx < synth_idx,
            "unrelated same-date txn (idx {unrelated_idx}) must precede the synth (idx {synth_idx})",
        );
    }

    #[test]
    fn test_merge_with_padding_synth_follows_an_unrelated_same_date_balance() {
        // The case #2188 was filed for. The placement rule (then
        // `pad_insertion_index`) used to return the index of the first
        // same-date `Balance`, which put the synth at
        // the FRONT of the date group whenever any unrelated balance shared
        // the pad's date -- ahead of the balance, the pad, and everything
        // else.
        //
        // Verified against beancount 3.2.3 on this exact shape: bean-query
        // reports the 2024-06-10 group as `balance pad transaction`. Before
        // the fix we reported `transaction balance pad`.
        //
        // The balance is on an account the pad does not touch, so it neither
        // consumes the pad nor is affected by it; only the ordering moved.
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:A")),
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:B")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Pad(Pad::new(date(2024, 6, 10), "Assets:A", "Equity:Opening")),
            // UNRELATED account, sharing the pad's date.
            Directive::Balance(Balance::new(
                date(2024, 6, 10),
                "Assets:B",
                Amount::new(dec!(0), "USD"),
            )),
            // The pad's own target, on a later date.
            Directive::Balance(Balance::new(
                date(2024, 6, 15),
                "Assets:A",
                Amount::new(dec!(100), "USD"),
            )),
        ];

        // Sorted the way the loader sorts before merging: `merge_with_padding`
        // only stable-sorts by DATE, so feeding it parse order would leave the
        // group as `pad, balance` and test a stream the pipeline never
        // produces. The type priority (Balance 2 before Pad 3) comes from
        // here.
        let mut directives = directives;
        rustledger_core::sort_directives(&mut directives);
        let merged = merge_with_padding(&directives, Padding::DEFAULT);

        let group: Vec<&Directive> = merged
            .iter()
            .filter(|d| d.date() == date(2024, 6, 10))
            .collect();
        let shape: Vec<&str> = group
            .iter()
            .map(|d| match d {
                Directive::Balance(_) => "balance",
                Directive::Pad(_) => "pad",
                Directive::Transaction(_) => "transaction",
                _ => "other",
            })
            .collect();
        assert_eq!(
            shape,
            vec!["balance", "pad", "transaction"],
            "the synth belongs at the END of its date group, after an \
             unrelated same-date balance (bean-query agrees)",
        );
    }

    #[test]
    fn test_merge_with_padding_spanned_places_the_synth_like_the_plain_merge() {
        // The THIRD consumer of the placement rule
        // (`merge_padding_into_sorted`), and the one with no test of its own
        // until #2188. The rule's own docs record that two of
        // its three copies were still prepending the last time it changed, so
        // each consumer is pinned separately rather than trusting that they
        // share a function today.
        //
        // Asserted against the plain merge rather than a hardcoded shape: the
        // point is that the two agree, so a future change to one is caught
        // even if it moves both tests' expected order.
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:A")),
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:B")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Pad(Pad::new(date(2024, 6, 10), "Assets:A", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 6, 10),
                "Assets:B",
                Amount::new(dec!(0), "USD"),
            )),
            Directive::Balance(Balance::new(
                date(2024, 6, 15),
                "Assets:A",
                Amount::new(dec!(100), "USD"),
            )),
        ];
        let mut directives = directives;
        rustledger_core::sort_directives(&mut directives);

        let spanned: Vec<Spanned<Directive>> = directives
            .iter()
            .cloned()
            .map(|d| Spanned::new(d, rustledger_core::Span::new(0, 1)))
            .collect();

        let plain = merge_with_padding(&directives, Padding::DEFAULT);
        let merged = merge_with_padding_spanned(&spanned, Padding::DEFAULT);

        let shape = |ds: &[Directive]| -> Vec<&'static str> {
            ds.iter()
                .filter(|d| d.date() == date(2024, 6, 10))
                .map(|d| match d {
                    Directive::Balance(_) => "balance",
                    Directive::Pad(_) => "pad",
                    Directive::Transaction(_) => "transaction",
                    _ => "other",
                })
                .collect()
        };
        let spanned_plain: Vec<Directive> = merged.iter().map(|s| s.value.clone()).collect();
        assert_eq!(
            shape(&spanned_plain),
            shape(&plain),
            "the spanned merge must place a synth exactly where the plain one does",
        );
        assert_eq!(
            shape(&spanned_plain),
            vec!["balance", "pad", "transaction"],
            "and that placement is the end of the date group",
        );
    }

    #[test]
    fn test_merge_with_padding_same_date_pad_balance_synthesizes_nothing() {
        // A pad and the balance it targets on the SAME date produce NO synth.
        // beancount checks a balance at the start of the day, so it is ordered
        // ahead of a same-date pad and consumes nothing; the pad is reported
        // "Unused Pad entry" and the account keeps its real figure (#2150).
        //
        // This test previously asserted the opposite -- that a synth exists and
        // precedes the Balance -- which is what let the bug through. On the
        // fixture below beancount reports 40.00 for the account where we
        // reported 100.00, and our own validator called the pad unused in the
        // same run that booked it.
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Pad(Pad::new(date(2024, 1, 2), "Assets:Bank", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 1, 2),
                "Assets:Bank",
                Amount::new(dec!(1000), "USD"),
            )),
        ];

        let merged = merge_with_padding(&directives, Padding::DEFAULT);

        assert!(
            !merged
                .iter()
                .any(|d| matches!(d, Directive::Transaction(t) if is_synthesized_pad(t))),
            "a same-date pad+balance must synthesize nothing; beancount leaves \
             the pad unused"
        );
        // The Pad itself survives, so `WHERE type = 'pad'` audits still see it.
        assert!(merged.iter().any(|d| matches!(d, Directive::Pad(_))));
    }

    #[test]
    fn test_pad_after_a_same_date_balance_still_serves_a_later_balance() {
        // A pad written after a balance on the same date is NOT consumed by
        // that balance -- it stays pending and satisfies the next one. Found
        // while reviewing #2150, and it was broken worse than the reported
        // case: the account came back with no balance at all and `check`
        // reported nothing, on a ledger bean-check accepts silently.
        //
        // Under the old Pad-before-Balance order the same-date balance ate the
        // pad, leaving the later assertion with nothing.
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:A")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:O")),
            Directive::Balance(Balance::new(
                date(2024, 6, 15),
                "Assets:A",
                Amount::new(dec!(0), "USD"),
            )),
            Directive::Pad(Pad::new(date(2024, 6, 15), "Assets:A", "Equity:O")),
            Directive::Balance(Balance::new(
                date(2024, 7, 1),
                "Assets:A",
                Amount::new(dec!(50), "USD"),
            )),
        ];

        let merged = merge_with_padding(&directives, Padding::DEFAULT);

        let synths = merged
            .iter()
            .filter(|d| matches!(d, Directive::Transaction(t) if is_synthesized_pad(t)))
            .count();
        assert_eq!(
            synths, 1,
            "the pad must satisfy the LATER balance, producing exactly one synth"
        );
    }

    #[test]
    fn test_merge_with_padding_earlier_pad_still_synthesizes_before_balance() {
        // The day-earlier case is the one that DOES pad, and the synth still
        // has to precede the balance so a mid-stream assertion check sees the
        // padded inventory. That ordering guarantee is what the old same-date
        // test was really protecting; it belongs here, where a synth exists.
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Pad(Pad::new(date(2024, 1, 2), "Assets:Bank", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 1, 3),
                "Assets:Bank",
                Amount::new(dec!(1000), "USD"),
            )),
        ];

        let merged = merge_with_padding(&directives, Padding::DEFAULT);

        let synth_idx = merged
            .iter()
            .position(|d| matches!(d, Directive::Transaction(t) if is_synthesized_pad(t)))
            .expect("an earlier pad must still synthesize");
        let balance_idx = merged
            .iter()
            .position(|d| matches!(d, Directive::Balance(_)))
            .expect("balance present");
        assert!(
            synth_idx < balance_idx,
            "synth (idx {synth_idx}) must precede the Balance (idx {balance_idx})",
        );
    }

    #[test]
    fn test_merge_with_padding_is_idempotent() {
        // Re-merging already-merged input must be a no-op, not a
        // double-count (and not an abort): embedders legitimately feed
        // load-full output — which is already merged — back into
        // query/window ops (rustledger#1712).
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Pad(Pad::new(date(2024, 1, 1), "Assets:Bank", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 1, 2),
                "Assets:Bank",
                Amount::new(dec!(1000), "USD"),
            )),
        ];
        let merged_once = merge_with_padding(&directives, Padding::DEFAULT);
        let merged_twice = merge_with_padding(&merged_once, Padding::DEFAULT);
        assert_eq!(merged_once.len(), merged_twice.len());
    }

    #[test]
    fn test_padding_transaction_has_p_flag() {
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Pad(Pad::new(date(2024, 1, 1), "Assets:Bank", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 1, 2),
                "Assets:Bank",
                Amount::new(dec!(1000.00), "USD"),
            )),
        ];

        let result = process_pads(&directives, Padding::DEFAULT);

        assert_eq!(result.padding_transactions.len(), 1);
        assert_eq!(result.padding_transactions[0].flag, 'P');
    }

    #[test]
    fn test_process_pads_multiple_currencies() {
        // From basic.beancount:
        // 2007-12-30 pad  Assets:Cash  Equity:Opening-Balances
        // 2007-12-31 balance  Assets:Cash  200 CAD
        // 2007-12-31 balance  Assets:Cash  300 USD
        //
        // A single pad should generate padding for BOTH currencies
        let directives = vec![
            Directive::Open(Open::new(date(2007, 1, 1), "Assets:Cash")),
            Directive::Open(Open::new(date(2007, 1, 1), "Equity:Opening")),
            Directive::Pad(Pad::new(
                date(2007, 12, 30),
                "Assets:Cash",
                "Equity:Opening",
            )),
            Directive::Balance(Balance::new(
                date(2007, 12, 31),
                "Assets:Cash",
                Amount::new(dec!(200), "CAD"),
            )),
            Directive::Balance(Balance::new(
                date(2007, 12, 31),
                "Assets:Cash",
                Amount::new(dec!(300), "USD"),
            )),
        ];

        let result = process_pads(&directives, Padding::DEFAULT);

        assert!(result.errors.is_empty(), "Should have no errors");
        assert_eq!(
            result.padding_transactions.len(),
            2,
            "Should generate TWO padding transactions (one per currency)"
        );

        // Check that we have both currencies padded
        let currencies: Vec<_> = result
            .padding_transactions
            .iter()
            .filter_map(|txn| txn.postings.first())
            .filter_map(|p| p.amount())
            .map(|a| a.currency.as_str())
            .collect();

        assert!(currencies.contains(&"CAD"), "Should pad CAD");
        assert!(currencies.contains(&"USD"), "Should pad USD");
    }

    #[test]
    fn test_process_pads_transaction_after_balance_ends_pad() {
        // Once a transaction affects the account after the balance assertions,
        // the pad should no longer apply to later balance assertions
        let directives = vec![
            Directive::Open(Open::new(date(2024, 1, 1), "Assets:Bank")),
            Directive::Open(Open::new(date(2024, 1, 1), "Equity:Opening")),
            Directive::Open(Open::new(date(2024, 1, 1), "Expenses:Food")),
            Directive::Pad(Pad::new(date(2024, 1, 1), "Assets:Bank", "Equity:Opening")),
            Directive::Balance(Balance::new(
                date(2024, 1, 2),
                "Assets:Bank",
                Amount::new(dec!(1000), "USD"),
            )),
            // Transaction after balance - this "consumes" the pad
            Directive::Transaction(
                Transaction::new(date(2024, 1, 3), "Spending")
                    .with_synthesized_posting(Posting::new(
                        "Assets:Bank",
                        Amount::new(dec!(-100), "USD"),
                    ))
                    .with_synthesized_posting(Posting::new(
                        "Expenses:Food",
                        Amount::new(dec!(100), "USD"),
                    )),
            ),
            // This balance should NOT use the pad (too late)
            Directive::Balance(Balance::new(
                date(2024, 1, 5),
                "Assets:Bank",
                Amount::new(dec!(900), "USD"),
            )),
        ];

        let result = process_pads(&directives, Padding::DEFAULT);

        // Should only generate one padding transaction (for the first balance)
        assert_eq!(result.padding_transactions.len(), 1);
        assert_eq!(
            result.padding_transactions[0]
                .postings
                .first()
                .and_then(|p| p.amount())
                .map(|a| a.number.clone()),
            Some(dec!(1000))
        );
    }

    /// The algorithm `merge_padding_into_sorted` replaced (#2904): insert each
    /// synth, in turn, at the end of its date group in the growing stream.
    /// Kept only as the reference the linear merge must agree with.
    fn one_by_one_insert_reference<T, F>(mut sorted: Vec<T>, synths: Vec<T>, date_of: F) -> Vec<T>
    where
        F: Fn(&T) -> NaiveDate,
    {
        for synth in synths {
            let synth_date = date_of(&synth);
            let mut end_of_group = 0;
            for (index, item) in sorted.iter().enumerate() {
                if date_of(item) <= synth_date {
                    end_of_group = index + 1;
                }
            }
            sorted.insert(end_of_group, synth);
        }
        sorted
    }

    /// The `n`th of a run of distinct, increasing dates (300 per year).
    fn nth_date(n: u64) -> NaiveDate {
        let n = u32::try_from(n % 1_500).expect("bounded");
        date(2020 + (n / 300) as i32, 1 + (n / 25) % 12, 1 + n % 25)
    }

    /// Deterministic xorshift, so the shapes below are reproducible.
    fn next_rand(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn test_merge_padding_into_sorted_matches_one_by_one_insert() {
        // Elements are (date, id); the id makes every element distinct, so
        // equality of the outputs pins ORDER, including among date ties.
        // Few distinct dates force heavy ties between originals and synths,
        // between synths, and synths dated before, inside and after the
        // stream; synths arrive in no particular date order.
        let day = nth_date;
        let mut state = 0x2904_u64;
        for round in 0..200 {
            let n = (next_rand(&mut state) % 40) as usize;
            let k = (next_rand(&mut state) % 12) as usize;
            let span = 1 + next_rand(&mut state) % 8;
            let mut sorted: Vec<(NaiveDate, usize)> = (0..n)
                .map(|id| (day(1 + next_rand(&mut state) % span), id))
                .collect();
            sorted.sort_by_key(|(d, _)| *d);
            // Synth dates may fall before the first or after the last original.
            let synths: Vec<(NaiveDate, usize)> = (0..k)
                .map(|id| (day(next_rand(&mut state) % (span + 2)), 1000 + id))
                .collect();

            let expected = one_by_one_insert_reference(sorted.clone(), synths.clone(), |e| e.0);
            let merged = merge_padding_into_sorted(sorted, synths, |e| e.0);
            assert_eq!(merged, expected, "round {round}");
        }
    }

    #[test]
    fn test_merge_with_padding_matches_one_by_one_insert_on_a_padded_ledger() {
        // End to end through `merge_with_padding`: many padded accounts whose
        // pads share dates with each other, with unrelated transactions and
        // with unrelated balances, in the order the loader feeds the merge.
        let mut directives = vec![Directive::Open(Open::new(
            date(2024, 1, 1),
            "Equity:Opening",
        ))];
        for i in 0..60u32 {
            let account = format!("Assets:A{i:02}");
            let pad_day = date(2024, 2, 1 + i % 5);
            directives.push(Directive::Open(Open::new(date(2024, 1, 1), &account)));
            directives.push(Directive::Transaction(
                Transaction::new(pad_day, "unrelated")
                    .with_synthesized_posting(Posting::new(
                        &account,
                        Amount::new(Number::from(i), "USD"),
                    ))
                    .with_synthesized_posting(Posting::new(
                        "Equity:Opening",
                        Amount::new(-Number::from(i), "USD"),
                    )),
            ));
            directives.push(Directive::Pad(Pad::new(
                pad_day,
                &account,
                "Equity:Opening",
            )));
            directives.push(Directive::Balance(Balance::new(
                date(2024, 2, 3 + i % 7),
                &account,
                Amount::new(Number::from(100 + i), "USD"),
            )));
        }
        rustledger_core::sort_directives(&mut directives);

        let mut sorted = directives.clone();
        sorted.sort_by_key(Directive::date);
        let synths: Vec<Directive> = process_pads(&directives, Padding::DEFAULT)
            .padding_transactions
            .into_iter()
            .map(Directive::Transaction)
            .collect();
        assert!(synths.len() > 30, "the shape must actually pad");
        let expected = one_by_one_insert_reference(sorted, synths, Directive::date);

        assert_eq!(merge_with_padding(&directives, Padding::DEFAULT), expected);
    }

    #[test]
    fn test_merge_padding_into_sorted_is_linear() {
        // #2904: one-at-a-time insertion scanned the whole stream per synth,
        // O(n x k), which made 40,000 padded accounts take ~35 s in BQL.
        // Count calls to the date accessor: the linear merge makes at most
        // two per element; the old insert made about n x k (25,000,000 here).
        let n = 5_000;
        let k = 5_000;
        let day = |n: usize| nth_date(n as u64);
        let mut sorted: Vec<NaiveDate> = (0..n).map(day).collect();
        sorted.sort();
        // Reverse date order, the worst case for a naive placement.
        let synths: Vec<NaiveDate> = (0..k).rev().map(day).collect();

        let calls = std::cell::Cell::new(0_usize);
        let merged = merge_padding_into_sorted(sorted, synths, |d| {
            calls.set(calls.get() + 1);
            *d
        });

        assert_eq!(merged.len(), n + k);
        assert!(merged.is_sorted());
        // `debug_assert!(is_sorted_by_key)` adds up to 2n more calls in a
        // debug build; it is not part of the merge's cost.
        let bound = 2 * (n + k) + if cfg!(debug_assertions) { 2 * n } else { 0 };
        assert!(
            calls.get() <= bound,
            "merge made {} date lookups for n = {n}, k = {k}; a linear merge \
             makes at most {bound}",
            calls.get(),
        );
    }

    #[test]
    fn explicit_pad_corrects_even_a_subcent_difference() {
        let directives = vec![
            transfer(date(2024, 1, 2), "Assets:A", dec!(100.004)),
            Directive::Pad(Pad::new(date(2024, 1, 3), "Assets:A", "Equity:O")),
            balance(date(2024, 1, 10), "Assets:A", dec!(100.00)),
        ];
        let strict = process_pads(&directives, Padding::DEFAULT);
        assert_eq!(strict.padding_transactions.len(), 1);
        assert_eq!(
            strict.padding_transactions[0].postings[0]
                .amount()
                .map(|a| a.number.clone()),
            Some(dec!(-0.004))
        );
        assert!(strict.errors.is_empty(), "{:?}", strict.errors);
    }
}
