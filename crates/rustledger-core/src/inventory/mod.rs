//! Inventory type representing a collection of positions.
//!
//! An [`Inventory`] tracks the holdings of an account as a collection of
//! [`Position`]s. It provides methods for adding and reducing positions
//! using different booking methods (FIFO, LIFO, STRICT, NONE).

// ratchet: fxhash-only — hot path; use FxHashMap/FxHashSet, not std SipHash collections (#1237).
use imbl::Vector;
use rustc_hash::FxHashMap;
use rustledger_core::Number;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use crate::{Account, Amount, CostSpec, Currency, Position, is_subaccount_or_equal};

/// Inline storage for `BookingResult::matched`.
///
/// STRICT booking (the default) always produces exactly one matched lot
/// per posting; FIFO / LIFO frequently match a single lot too. Inline
/// cap of 1 covers the hot case with zero heap allocation while still
/// spilling to the heap for multi-lot matches.
///
/// **API surface note**: this is `pub(crate)` deliberately — we don't
/// want to commit downstream consumers to `smallvec` as part of our
/// public API contract. External code reads `BookingResult.matched` via
/// the slice deref (`.iter()`, `.len()`, indexing) which works
/// transparently. The concrete `SmallVec<[Position; 1]>` type is still
/// reachable via the field type but isn't promoted into the crate root.
pub(crate) type MatchedLots = SmallVec<[Position; 1]>;

mod booking;

/// Booking method determines how lots are matched when reducing positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[cfg_attr(
    feature = "rkyv",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub enum BookingMethod {
    /// Lots must match exactly (unambiguous).
    /// If multiple lots match the cost spec, an error is raised.
    #[default]
    Strict,
    /// Like STRICT, but exact-size matches accept oldest lot.
    /// If reduction amount equals total inventory, it's considered unambiguous.
    StrictWithSize,
    /// First In, First Out. Oldest lots are reduced first.
    Fifo,
    /// Last In, First Out. Newest lots are reduced first.
    Lifo,
    /// Highest In, First Out. Highest-cost lots are reduced first.
    Hifo,
    /// Average cost booking. All lots of a currency are merged.
    Average,
    /// No cost tracking. Units are reduced without matching lots.
    None,
}

impl FromStr for BookingMethod {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_uppercase().as_str() {
            "STRICT" => Ok(Self::Strict),
            "STRICT_WITH_SIZE" => Ok(Self::StrictWithSize),
            "FIFO" => Ok(Self::Fifo),
            "LIFO" => Ok(Self::Lifo),
            "HIFO" => Ok(Self::Hifo),
            "AVERAGE" => Ok(Self::Average),
            "NONE" => Ok(Self::None),
            _ => Err(format!("unknown booking method: {s}")),
        }
    }
}

impl fmt::Display for BookingMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Strict => write!(f, "STRICT"),
            Self::StrictWithSize => write!(f, "STRICT_WITH_SIZE"),
            Self::Fifo => write!(f, "FIFO"),
            Self::Lifo => write!(f, "LIFO"),
            Self::Hifo => write!(f, "HIFO"),
            Self::Average => write!(f, "AVERAGE"),
            Self::None => write!(f, "NONE"),
        }
    }
}

/// Controls which positions are considered when checking whether incoming
/// units reduce (i.e. have the opposite sign of) an existing inventory.
///
/// - [`AllPositions`](ReductionScope::AllPositions): every position is
///   considered, regardless of whether it carries a cost.
/// - [`CostBearingOnly`](ReductionScope::CostBearingOnly): only positions
///   with a cost are considered. Booking's reduction gate does NOT use it
///   (it considers every position, as beancount does; see
///   [`Inventory::is_booking_reduction`]); it remains for asking about lots
///   alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReductionScope {
    /// Consider all positions (cost-bearing and simple).
    AllPositions,
    /// Consider only positions that carry a cost.
    CostBearingOnly,
}

/// A cost stated on an AVERAGE sale that its pool refuses: what
/// [`average_claim_mismatch`] reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AverageClaimMiss {
    /// The number the claim states: the per-unit cost, or the total for a
    /// total or compound claim.
    pub stated: Number,
    /// The pool, exactly, in the claim's form: its average per unit, or what
    /// the units sold cost at it.
    pub exact: rustledger_core::Number,
    /// Whether the claim is a total (`{{T}}`, `{a # b}`) rather than a
    /// per-unit cost.
    pub total: bool,
}

/// A stated average must equal the pool average exactly. Compare total
/// claims in the same units as the written amount.
#[must_use]
pub fn average_claim_mismatch(
    written: crate::CostNumber,
    reduction: Number,
    pool: &(rustledger_core::Number, rustledger_core::Number),
) -> Option<AverageClaimMiss> {
    use crate::CostNumber;
    let (pool_units, pool_total) = pool;
    if reduction.is_zero() || pool_units.is_zero() {
        return None;
    }
    let units = reduction.abs();
    let (stated, total) = match written {
        CostNumber::PerUnit { value } => (value, false),
        CostNumber::Total { value } => (value, true),
        CostNumber::PerUnitFromTotal(b) => (b.total, true),
        CostNumber::Compound { per_unit, total } => (per_unit * &units + total, true),
    };
    let mut exact = pool_total / pool_units;
    if total {
        exact *= units;
    }
    (stated != exact).then_some(AverageClaimMiss {
        stated,
        exact,
        total,
    })
}

/// Result of a booking operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookingResult {
    /// Positions that were matched/reduced.
    ///
    /// Backed by [`SmallVec<[Position; 1]>`](smallvec::SmallVec) so the
    /// single-match common case (always true under STRICT, common under
    /// FIFO/LIFO) doesn't touch the heap. The concrete type derefs to
    /// `[Position]`, so read-side patterns like `.iter()`,
    /// `.len()`, `.is_empty()`, and indexing work unchanged.
    ///
    /// **Breaking API change in 0.15.0**: prior versions used
    /// `Vec<Position>`. Downstream code that named the type explicitly
    /// (`let v: Vec<Position> = result.matched`) or called Vec-specific
    /// methods (`.capacity()`, `.reserve()`) needs to adapt; reading
    /// the field through the slice deref keeps working.
    pub matched: MatchedLots,
    /// The cost basis of the matched positions (for capital gains).
    pub cost_basis: Option<Amount>,
}

/// Error that can occur during booking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BookingError {
    /// Multiple lots match but booking method requires unambiguous match.
    AmbiguousMatch {
        /// Number of lots that matched.
        num_matches: usize,
        /// The currency being reduced.
        currency: crate::Currency,
    },
    /// No lots match the cost specification.
    NoMatchingLot {
        /// The currency being reduced.
        currency: crate::Currency,
        /// The cost spec that didn't match.
        cost_spec: CostSpec,
    },
    /// Not enough units in matching lots.
    InsufficientUnits {
        /// The currency being reduced.
        currency: crate::Currency,
        /// Units requested.
        requested: Number,
        /// Units available.
        available: Number,
    },
    /// Currency mismatch between reduction and inventory.
    CurrencyMismatch {
        /// Expected currency.
        expected: crate::Currency,
        /// Got currency.
        got: crate::Currency,
    },
    /// A `{*}` merge produced a different pool than booking recorded (#2068).
    ///
    /// `{*}` is an OPERATION, not a filter: unlike every other cost spec it
    /// restructures the lots before selecting from them. Booking therefore
    /// carries the marker into application rather than resolving it into a
    /// per-unit cost, because the lot it would name does not exist until the
    /// merge runs.
    ///
    /// The consequence is that a booked posting carrying `{*}` re-executes the
    /// merge when applied, so it is only meaningful against the state it was
    /// booked against. Booking also records the pool cost it computed, and
    /// application checks it here — turning "applied against different state,
    /// silently different answer" into a reported error.
    MergeMismatch {
        /// The commodity being reduced (e.g. `AAPL`).
        currency: crate::Currency,
        /// The per-unit pool cost booking recorded, in the cost currency.
        expected: crate::Amount,
        /// The per-unit pool cost the merge would produce, in the cost currency.
        ///
        /// Carried as an [`Amount`] rather than a bare number
        /// so the message reads `110.00 USD`: the pool cost is denominated in
        /// the COST currency, which is not the commodity in `currency`.
        got: crate::Amount,
    },
    /// A `{*}` merge's cost spec states something the merged pool is not
    /// (#2398).
    ///
    /// `{*}` computes its cost, so anything else the spec names can only be a
    /// claim about the result: a cost or currency asserts the pool's, and a
    /// date or label describes a lot the merge never builds (the pool is
    /// undated and unlabeled). Dropping the claim silently hid exactly the
    /// case it exists to catch: a ledger whose author expected another pool.
    MergeSpecMismatch {
        /// The commodity being reduced (e.g. `AAPL`).
        currency: crate::Currency,
        /// Which part of the spec disagrees, and with what.
        detail: MergeSpecMismatch,
    },
    /// An AVERAGE sale's cost spec states a cost the pool is not (#2603).
    ///
    /// An AVERAGE reduction sells at the pool's average cost, so a cost
    /// written on it can only be a claim about that average, the way a cost
    /// on any other method's sale is a filter no lot may fail. It is checked
    /// rather than dropped: it must be a correct rounding of the pool's exact
    /// average at the precision written, as a `{*}` claim must
    /// ([`Self::MergeSpecMismatch`]). `-1 X {99.00 EUR}` from a pool held at
    /// 11.00 EUR used to book at 11.00 without a word.
    AverageSpecMismatch {
        /// The commodity being reduced (e.g. `AAPL`).
        currency: crate::Currency,
        /// The cost the spec states: per unit, or the total for a `{{T}}`
        /// or compound spec (both parts combined).
        stated: crate::Amount,
        /// The pool's cost in the same form: its average per unit, or what the
        /// reduced units cost at that average, rounded to the places that
        /// tell it apart from `stated`.
        pool: crate::Amount,
        /// Whether `stated` and `pool` are totals rather than per-unit costs.
        total: bool,
    },
    /// An AVERAGE sale's cost spec writes a date or label (#2627).
    ///
    /// An AVERAGE sale sells from the account's pool, one lot with no date or
    /// label, so a date or label written on its spec describes a lot that does
    /// not exist, as on a `{*}` sale ([`MergeSpecMismatch::DateOrLabel`]). It
    /// used to be dropped without a word.
    AverageSpecDateOrLabel {
        /// The commodity being reduced (e.g. `AAPL`).
        currency: crate::Currency,
        /// The date or label as the spec writes it (`2024-01-02`,
        /// `"lot-a"`).
        stated: String,
    },
    /// The stated signed total disagrees with the exact cost of the lot.
    InvalidLotTotal,
    /// A per-unit cost cannot be derived from zero units.
    ZeroQuantity {
        /// Currency of the cost.
        currency: crate::Currency,
    },
}

/// What a `{*}` merge spec states that the merged pool is not; see
/// [`BookingError::MergeSpecMismatch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeSpecMismatch {
    /// A per-unit cost, `{*, 100.00 USD}`, that is not the pool's per-unit
    /// cost at the precision written.
    PerUnit {
        /// The per-unit cost the spec states.
        stated: crate::Amount,
        /// The pool's per-unit cost, rounded to the places `stated` writes.
        pool: crate::Amount,
    },
    /// A total, `{{*, 550.00 USD}}` or `{*, 100 # 50 USD}`, that is not what
    /// the reduced units cost at the pool's price.
    Total {
        /// The total the spec states, compound costs combined.
        stated: crate::Amount,
        /// What the reduced units cost at the pool's per-unit cost, rounded
        /// to the places `stated` writes.
        pool: crate::Amount,
    },
    /// A cost currency the pool is not held in.
    Currency {
        /// The currency the spec states.
        stated: crate::Currency,
        /// The pool's cost currency.
        pool: crate::Currency,
    },
    /// A date or label, rendered as written (`2024-01-02`, `"lot-a"`).
    DateOrLabel {
        /// The date or label as the spec writes it.
        stated: String,
    },
    /// The posting reduces no lot, so no merge runs (#2418). A buy adds a
    /// lot, and a sale with nothing to sell from opens a short; either way
    /// there is no pool for `{*}` to merge before selling.
    NoReduction {
        /// Whether the account already books AVERAGE, which pools its lots on
        /// every sale; otherwise the message suggests it.
        average: bool,
    },
    /// The account books with NONE, which never reduces or merges a lot, so
    /// a `{*}` sale there merges nothing (#2418).
    NoneBooking,
    /// The posting's units are elided (`X {*, 110.00 USD}`). Booking runs the
    /// merge and checks the spec against its pool before interpolation solves
    /// the units, so there is nothing to merge yet (#2418).
    UnitsElided,
}

/// A cost spec's date or label as written (`2024-01-02`, `"lot-a"`), the date
/// first when it has both, or `None` when it has neither.
fn spec_date_or_label(spec: &CostSpec) -> Option<String> {
    match (&spec.date, &spec.label) {
        (Some(date), _) => Some(date.to_string()),
        (None, Some(label)) => Some(format!("\"{label}\"")),
        (None, None) => None,
    }
}

/// Refuse a date or label on the spec of an AVERAGE sale (#2627): the pool is
/// one undated, unlabeled lot, so either describes no lot. The one check
/// behind `reduce` and `try_reduce`, so a preview refuses what the reduction
/// would.
fn check_average_spec_date_or_label(spec: &CostSpec, units: &Amount) -> Result<(), BookingError> {
    match spec_date_or_label(spec) {
        Some(stated) => Err(BookingError::AverageSpecDateOrLabel {
            currency: units.currency.clone(),
            stated,
        }),
        None => Ok(()),
    }
}

impl fmt::Display for MergeSpecMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PerUnit { stated, pool } => write!(
                f,
                "the merged pool costs {pool} per unit, not the {stated} the cost spec states"
            ),
            Self::Total { stated, pool } => write!(
                f,
                "the reduced units cost {pool} at the merged pool's price, not the total \
                 {stated} the cost spec states"
            ),
            Self::Currency { stated, pool } => write!(
                f,
                "the merged pool is held at a cost in {pool}, not the {stated} the cost spec \
                 states"
            ),
            Self::DateOrLabel { stated } => write!(
                f,
                "the merge builds one lot with no date or label, so the cost spec's {stated} \
                 describes no lot; remove it"
            ),
            Self::NoReduction { average: false } => write!(
                f,
                "the posting reduces no lot, so there is no pool to merge; remove the `*` \
                 (book the account AVERAGE to hold it at its average cost)"
            ),
            Self::NoReduction { average: true } => write!(
                f,
                "the posting reduces no lot, so there is no pool to merge; remove the `*` \
                 (the account books AVERAGE, which pools its lots on every sale already)"
            ),
            Self::NoneBooking => write!(
                f,
                "the account books NONE, which never reduces or merges lots; remove the `*`"
            ),
            Self::UnitsElided => write!(
                f,
                "the posting's units are elided, and a merge is booked before interpolation \
                 could solve them; write the units"
            ),
        }
    }
}

impl fmt::Display for BookingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MergeMismatch {
                currency,
                expected,
                got,
            } => write!(
                f,
                "{{*}} merge of {currency} would produce a pool cost of {got}, \
                 but booking recorded {expected}: this posting is being applied \
                 against different inventory than it was booked against"
            ),
            Self::AmbiguousMatch {
                num_matches,
                currency,
            } => write!(
                f,
                "Ambiguous match: {num_matches} lots match for {currency}"
            ),
            Self::NoMatchingLot {
                currency,
                cost_spec,
            } => {
                write!(f, "No matching lot for {currency} with cost {cost_spec}")
            }
            Self::InsufficientUnits {
                currency,
                requested,
                available,
            } => write!(
                f,
                "Insufficient units of {currency}: requested {requested}, available {available}"
            ),
            Self::CurrencyMismatch { expected, got } => {
                write!(f, "Currency mismatch: expected {expected}, got {got}")
            }
            Self::MergeSpecMismatch { currency, detail } => {
                write!(f, "{{*}} merge of {currency}: {detail}")
            }
            Self::AverageSpecMismatch {
                currency,
                stated,
                pool,
                total: false,
            } => write!(
                f,
                "AVERAGE pool of {currency} costs {pool} per unit, not the {stated} the cost \
                 spec states; write the pool's cost or leave the spec empty"
            ),
            Self::AverageSpecMismatch {
                currency,
                stated,
                pool,
                total: true,
            } => write!(
                f,
                "AVERAGE pool of {currency}: the reduced units cost {pool} at the pool's \
                 average, not the total {stated} the cost spec states; write the pool's cost \
                 or leave the spec empty"
            ),
            Self::AverageSpecDateOrLabel { currency, stated } => write!(
                f,
                "AVERAGE pool of {currency} is one lot with no date or label, so the cost \
                 spec's {stated} describes no lot; remove it"
            ),
            Self::InvalidLotTotal => f.write_str(
                "a lot total requires a cost and must equal signed units times unit cost",
            ),
            Self::ZeroQuantity { currency } => {
                write!(f, "cannot divide a {currency} cost by zero units")
            }
        }
    }
}

impl std::error::Error for BookingError {}

impl BookingError {
    /// Wrap this booking error with the account context that produced it.
    ///
    /// `Inventory` itself doesn't know which account it belongs to, so the
    /// raw `BookingError` carries no `account` field. The caller (booking
    /// engine, validator) knows the account and uses this constructor to
    /// produce the user-facing error.
    ///
    /// The resulting [`AccountedBookingError`] is the **single canonical
    /// rendering** of an inventory failure for user-facing output. Both the
    /// booking layer and the validator format errors via this type so the
    /// wording cannot drift between them — the failure mode that produced
    /// #748.
    #[must_use]
    pub const fn with_account(self, account: crate::Account) -> AccountedBookingError {
        AccountedBookingError {
            error: self,
            account,
        }
    }
}

/// A [`BookingError`] paired with the account that produced it.
///
/// This is the canonical user-facing inventory error type. Its `Display`
/// impl is the **single source of truth** for booking-error wording across
/// `rustledger-booking` and `rustledger-validate`. Conformance assertions
/// (e.g. pta-standards `reduction-exceeds-inventory` requires the literal
/// substring `"not enough"`) are pinned by this Display.
///
/// Construct via [`BookingError::with_account`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountedBookingError {
    /// The underlying inventory-level error.
    pub error: BookingError,
    /// The account whose inventory produced the error.
    pub account: crate::Account,
}

impl fmt::Display for AccountedBookingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.error {
            // The currency is already named in the inner message; the account
            // is the context this wrapper exists to add.
            BookingError::InvalidLotTotal => write!(f, "{}: {}", self.account, self.error),
            BookingError::ZeroQuantity { .. } => write!(f, "{}: {}", self.account, self.error),
            BookingError::MergeMismatch { .. }
            | BookingError::MergeSpecMismatch { .. }
            | BookingError::AverageSpecMismatch { .. }
            | BookingError::AverageSpecDateOrLabel { .. } => {
                write!(f, "{}: {}", self.account, self.error)
            }
            BookingError::InsufficientUnits {
                requested,
                available,
                ..
            } => write!(
                f,
                "Not enough units in {}: requested {}, available {}; not enough to reduce",
                self.account, requested, available
            ),
            BookingError::NoMatchingLot { currency, .. } => {
                write!(f, "No matching lot for {} in {}", currency, self.account)
            }
            BookingError::AmbiguousMatch {
                num_matches,
                currency,
            } => write!(
                f,
                "Ambiguous lot match for {}: {} lots match in {}",
                currency, num_matches, self.account
            ),
            // Currency mismatch is semantically a specialization of
            // NoMatchingLot (there is no lot for the given currency in this
            // inventory), so we render and classify it the same way. Consumers
            // filtering on E4001 don't need to special-case CurrencyMismatch.
            //
            // This variant is defensive: no `Inventory::reduce` path in
            // `rustledger-core` currently emits it, but we still render it
            // consistently in case a future emission site is added.
            BookingError::CurrencyMismatch { got, .. } => {
                write!(f, "No matching lot for {} in {}", got, self.account)
            }
        }
    }
}

impl std::error::Error for AccountedBookingError {}
/// How an [`Inventory`] holds its positions.
///
/// The two backings exist because the two uses want opposite things, and a
/// single choice was measurably wrong for one of them:
///
/// * **Booking** mutates an inventory constantly — `add`, and a `reduce` that
///   filters, sorts and then indexes matched lots — and snapshots it only on
///   the rollback path. It wants contiguous storage:
///   O(1) indexing and cache-friendly iteration.
/// * **BQL's JOURNAL running balance** is only appended to, and is CLONED
///   once per output row. It wants structural sharing: N snapshots costing
///   O(base + sum of deltas) rather than O(N x base) (#1086 — measured at
///   32.7 MB peak RSS for 2000 lots x 2000 rows; a contiguous clone per row
///   holds ~2M positions instead).
///
/// Holding everything in the persistent vector made every reduction pay RRB
/// costs: on a lot-heavy workload `imbl::Vector`'s iterator alone was ~13% of
/// all instructions, and indexed access inside `reduce_ordered` is O(log M)
/// per lookup rather than O(1). Holding everything contiguously reintroduces
/// the #1086 blow-up. So the representation follows the use.
#[derive(Debug, Clone)]
enum PositionStore {
    /// Contiguous — booking's working representation.
    ///
    /// SPARSE: a slot holding `None` is a lot a reduction drained and removed.
    /// Removing by shifting renumbers every later lot, and lot indices have to
    /// survive removals for a cost-keyed match index to be possible at all.
    /// Tombstoning makes removal O(1) and leaves every other slot untouched.
    ///
    /// `None` is NOT the same as a zero-unit position. A zero-unit lot is live
    /// and visible — cost-less lots can merge through zero — and
    /// [`Inventory::len`] is documented as counting them. A tombstone is a lot
    /// that is GONE. Encoding one as the other would make drained lots visible
    /// to `Serialize`, the FFI and wasm converters, the account validator and
    /// `report balances`, and would change what `currency_accounts` sees when
    /// it branches on `inv.len() == 1` to match Python.
    Owned(Slots),
    /// Structurally shared — BQL's snapshot representation, and dense: BQL
    /// clones snapshots but never books against them, so it has no removals to
    /// keep indices stable across.
    ///
    /// Each lot sits behind its own `Arc`, so a copy-on-write node is 64
    /// pointers rather than 64 positions. BQL clones the running balance once
    /// per row and the next row's `add` writes to it, which copies the node it
    /// writes through: with positions stored inline that was a ~6 KB node per
    /// row (most of `add`'s cost on a 20k-row journal, and the RSS of every
    /// row's snapshot), even for a balance of one position. Now it is the
    /// pointer node plus the one lot the add changes; the lots it does not
    /// touch stay shared with the earlier snapshots.
    Shared(Vector<Arc<Position>>),
}

/// Iterator over [`PositionStore`], as a stack-allocated enum.
///
/// Deliberately NOT `Box<dyn Iterator>`: `iter` is called from `units`,
/// `merge`, `at_cost`, equality and every reduction pass, so boxing would put
/// a heap allocation and a dynamic dispatch on paths this change exists to
/// make cheaper. Copilot's catch on #2056.
enum PositionStoreIter<'a> {
    Owned(std::iter::Flatten<std::slice::Iter<'a, Option<Position>>>),
    Shared(SharedIter<'a>),
}

/// The `Shared` backing's iterator: each element is a lot behind its own
/// `Arc` (see [`PositionStore::Shared`]), read through it.
type SharedIter<'a> = std::iter::Map<
    imbl::vector::Iter<'a, Arc<Position>, imbl::shared_ptr::DefaultSharedPtr>,
    fn(&'a Arc<Position>) -> &'a Position,
>;

impl<'a> Iterator for PositionStoreIter<'a> {
    type Item = &'a Position;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Owned(i) => i.next(),
            Self::Shared(i) => i.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Owned(i) => i.size_hint(),
            Self::Shared(i) => i.size_hint(),
        }
    }
}

/// The sparse backing: slots plus the number that are live.
///
/// `live` is maintained rather than counted because `len`, `is_empty` and the
/// compaction trigger all run per reduction, and an O(slots) scan there is
/// exactly the cost tombstones exist to avoid.
#[derive(Debug, Clone, Default)]
struct Slots {
    entries: Vec<Option<Position>>,
    live: usize,
    /// Prior contents of every slot this transaction has touched, so a failed
    /// transaction can be undone without having copied the whole account.
    ///
    /// `None` while not recording. Recorded lazily and ONCE per slot — the
    /// first write captures what to restore; later writes to the same slot are
    /// already covered.
    ///
    /// Recording lives here, in the backing, rather than at the eleven call
    /// sites that mutate positions. Those all funnel through this type's
    /// primitives and the field is private, so covering the primitives is
    /// complete by construction; covering call sites would be complete only
    /// until someone adds a twelfth.
    undo: Option<Vec<(usize, Option<Position>)>>,
    /// Slots already captured in `undo`, for O(1) "have I recorded this?".
    ///
    /// This bounds the log's size and cost; it is not what makes rollback
    /// correct. Restoring in reverse order already makes a duplicate entry
    /// harmless, because the earliest capture is applied last. Removing this
    /// therefore does not fail any test — it just lets the log grow.
    ///
    /// A linear scan of the log reads fine for a transaction touching one or
    /// two slots, but `{*}` merge records every matched lot, which made
    /// recording O(k^2) in the lots merged — a fresh quadratic inside the
    /// change that removed one. Hashing a `usize` with `FxHash` is a couple of
    /// instructions, so the common case loses nothing.
    undo_seen: rustc_hash::FxHashSet<usize>,
}

impl Slots {
    fn from_live(positions: Vec<Position>) -> Self {
        let live = positions.len();
        Self {
            entries: positions.into_iter().map(Some).collect(),
            live,
            undo: None,
            undo_seen: rustc_hash::FxHashSet::default(),
        }
    }

    /// Capture slot `i`'s current contents, if recording and not already held.
    ///
    /// The "already held" check is a linear scan. A transaction touches one or
    /// two slots, where a scan beats hashing; the worst case is a `{*}` merge,
    /// which records every matched lot and makes this O(k^2) in the lots
    /// merged. That is bounded by one transaction and by an operation that is
    /// rare, which is why it is not a set.
    fn record(&mut self, i: usize) {
        if self.undo.is_none() {
            return;
        }
        if !self.undo_seen.insert(i) {
            return;
        }
        let prior = self.entries.get(i).cloned().flatten();
        if let Some(log) = self.undo.as_mut() {
            log.push((i, prior));
        }
    }

    /// Tombstone slot `i`, keeping `live` in step.
    ///
    /// Out of range is a caller bug, not a condition: slot indices come from
    /// `iter_slots` or `push_slot` and are internal throughout. It cannot
    /// panic in release — silently skipping is better than aborting on a
    /// ledger — but it must not pass unnoticed in a test run, or a desynced
    /// `live` count shows up later as a wrong compaction trigger with nothing
    /// pointing back here.
    fn set_dead(&mut self, i: usize) {
        self.record(i);
        debug_assert!(
            i < self.entries.len(),
            "set_dead called with out-of-range slot {i} (of {})",
            self.entries.len(),
        );
        if let Some(entry) = self.entries.get_mut(i)
            && entry.take().is_some()
        {
            self.live -= 1;
        }
    }
}

/// Iterator over [`PositionStore`] yielding each live position with its SLOT
/// index — the index [`std::ops::Index`] accepts, not a running count.
///
/// A stack-allocated enum for the same reason as [`PositionStoreIter`]: this
/// runs inside every reduction and must not box.
enum SlotIter<'a> {
    Owned(std::iter::Enumerate<std::slice::Iter<'a, Option<Position>>>),
    Shared(std::iter::Enumerate<SharedIter<'a>>),
}

/// [`PositionStore::iter`] over the `Shared` backing.
fn shared_iter(v: &Vector<Arc<Position>>) -> SharedIter<'_> {
    v.iter().map(|p| &**p)
}

impl<'a> SlotIter<'a> {
    fn new(store: &'a PositionStore) -> Self {
        match store {
            PositionStore::Owned(v) => Self::Owned(v.entries.iter().enumerate()),
            PositionStore::Shared(v) => Self::Shared(shared_iter(v).enumerate()),
        }
    }
}

impl<'a> Iterator for SlotIter<'a> {
    type Item = (usize, &'a Position);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Owned(i) => {
                // Skip tombstones, but keep the REAL slot number of what we do
                // yield: that number is what comes back through `Index`.
                for (slot, entry) in i.by_ref() {
                    if let Some(position) = entry {
                        return Some((slot, position));
                    }
                }
                None
            }
            Self::Shared(i) => i.next(),
        }
    }
}

impl Default for PositionStore {
    fn default() -> Self {
        Self::Owned(Slots::default())
    }
}

impl PositionStore {
    /// Every live position paired with the index that [`Index`] will accept
    /// for it.
    ///
    /// Today this is exactly `iter().enumerate()`, because every element of
    /// the backing store is live. It exists as its own method because that
    /// equivalence is a PROPERTY OF THE CURRENT STORAGE, not a law: the
    /// reduction paths collect indices here and hand them back through
    /// `Index`/`IndexMut`, so anything that makes the backing sparse — the
    /// tombstoned lots that would let a cost-keyed index survive removals —
    /// silently desynchronises the two unless every such site goes through
    /// one place. This is that place.
    ///
    /// [`Index`]: std::ops::Index
    fn iter_slots(&self) -> impl Iterator<Item = (usize, &Position)> {
        // Real slot numbers, skipping tombstones — NOT a running count of live
        // positions. The reduction paths hand these back to `Index`.
        SlotIter::new(self)
    }

    /// Live positions, dropping tombstones. This is what `Serialize`, the FFI
    /// converters and every external consumer see, so a drained lot stays
    /// invisible exactly as it was when removal shifted the vector.
    fn iter(&self) -> PositionStoreIter<'_> {
        match self {
            Self::Owned(v) => PositionStoreIter::Owned(v.entries.iter().flatten()),
            Self::Shared(v) => PositionStoreIter::Shared(shared_iter(v)),
        }
    }

    /// Number of LIVE positions. Tombstones are not positions.
    fn len(&self) -> usize {
        match self {
            Self::Owned(v) => v.live,
            Self::Shared(v) => v.len(),
        }
    }

    /// Number of slots, live or not — the exclusive upper bound on a valid
    /// slot index, and what `push_slot` returns for the slot it fills.
    fn slot_count(&self) -> usize {
        match self {
            Self::Owned(v) => v.entries.len(),
            Self::Shared(v) => v.len(),
        }
    }

    /// How many slots are tombstones.
    const fn dead(&self) -> usize {
        match self {
            Self::Owned(v) => v.entries.len() - v.live,
            Self::Shared(_) => 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get(&self, i: usize) -> Option<&Position> {
        match self {
            Self::Owned(v) => v.entries.get(i).and_then(Option::as_ref),
            Self::Shared(v) => v.get(i).map(|p| &**p),
        }
    }

    /// Append a position, returning the slot index it landed in.
    ///
    /// The slot is `slot_count()`, not `len()`: with tombstones present those
    /// differ, and `simple_index` stores slots.
    fn push_slot(&mut self, p: Position) -> usize {
        let slot = self.slot_count();
        match self {
            Self::Owned(v) => {
                if let Some(log) = v.undo.as_mut() {
                    log.push((slot, None));
                    v.undo_seen.insert(slot);
                }
                v.entries.push(Some(p));
                v.live += 1;
            }
            Self::Shared(v) => v.push_back(Arc::new(p)),
        }
        slot
    }

    /// Remove the position in slot `i`, leaving a tombstone behind so no other
    /// slot is renumbered.
    fn remove(&mut self, i: usize) {
        match self {
            Self::Owned(v) => v.set_dead(i),
            Self::Shared(v) => {
                v.remove(i);
            }
        }
    }

    /// Drop positions failing `f`. On the sparse backing they become
    /// tombstones, so no surviving lot is renumbered.
    fn retain(&mut self, mut f: impl FnMut(&Position) -> bool) {
        match self {
            Self::Owned(v) => {
                for i in 0..v.entries.len() {
                    if v.entries[i].as_ref().is_some_and(|p| !f(p)) {
                        v.set_dead(i);
                    }
                }
            }
            Self::Shared(v) => v.retain(|p| f(p)),
        }
    }

    /// Start recording an undo log, discarding any previous one.
    fn begin_undo(&mut self) {
        if let Self::Owned(v) = self {
            v.undo = Some(Vec::new());
            v.undo_seen.clear();
        }
    }

    /// Stop recording and discard the log — the transaction committed.
    fn commit_undo(&mut self) {
        if let Self::Owned(v) = self {
            v.undo = None;
            v.undo_seen.clear();
        }
    }

    /// Restore every slot the log captured, newest first, and stop recording.
    ///
    /// Newest first, for two reasons that are easy to conflate.
    ///
    /// The visible one: slots CREATED by this transaction are popped from the
    /// end while they are still last, so failed transactions do not leave dead
    /// slots behind. Forward order would merely leave tombstones that
    /// compaction reclaims, so a mutation swapping the order survives the
    /// suite — expected, not a coverage gap.
    ///
    /// The load-bearing one: reverse order is what makes a slot recorded MORE
    /// THAN ONCE safe. The earliest capture holds the true prior value, and
    /// reverse iteration applies it last, so it wins. `record` deduplicates, so
    /// duplicates should not arise — but the two mechanisms are independent,
    /// and dropping BOTH is what would corrupt a rollback. Changing this to
    /// forward order is only safe while the deduplication holds.
    fn rollback_undo(&mut self) {
        let Self::Owned(v) = self else {
            return;
        };
        let Some(log) = v.undo.take() else {
            return;
        };
        v.undo_seen.clear();
        for (slot, prior) in log.into_iter().rev() {
            // The slot existed: put back exactly what was there. Otherwise it
            // was created by this transaction (or was already a tombstone), so
            // it must end up not-live — dropped entirely when it is the last
            // one, so slot numbers do not drift upward across failed
            // transactions.
            if let Some(position) = prior {
                if v.entries[slot].is_none() {
                    v.live += 1;
                }
                v.entries[slot] = Some(position);
            } else {
                if v.entries[slot].is_some() {
                    v.live -= 1;
                }
                v.entries[slot] = None;
                if slot + 1 == v.entries.len() {
                    v.entries.pop();
                }
            }
        }
    }

    /// Physically drop tombstones, renumbering the slots that remain.
    ///
    /// INVALIDATES every slot index, so callers must hold none and must
    /// rebuild anything keyed by slot. Reductions never span this: it runs
    /// before planning, when nothing is held.
    fn compact_slots(&mut self) {
        if let Self::Owned(v) = self {
            v.entries.retain(Option::is_some);
            debug_assert_eq!(
                v.entries.len(),
                v.live,
                "compaction must leave only live slots"
            );
        }
    }

    /// [`Self::retain`], with each position's slot index — the same index
    /// [`Self::iter_slots`] reports and [`Index`] accepts.
    ///
    /// `reduce_merge` needs this: it selects lots through `iter_slots` and
    /// then drops exactly those. Written with a plain `retain` and a counter
    /// incremented per visit, that is only correct while every element the
    /// store holds is a live position visited in order — the same dense-store
    /// assumption `iter_slots` exists to keep in one place, arriving by a
    /// second route that `iter_slots` cannot cover. A sparse store whose
    /// `retain` skips dead slots would leave the counter numbering live
    /// positions while the selection numbered real slots, and `{*}` merges
    /// would delete the wrong lots.
    ///
    /// [`Index`]: std::ops::Index
    fn retain_slots(&mut self, mut f: impl FnMut(usize, &Position) -> bool) {
        match self {
            Self::Owned(v) => {
                for i in 0..v.entries.len() {
                    if v.entries[i].as_ref().is_some_and(|p| !f(i, p)) {
                        v.set_dead(i);
                    }
                }
            }
            // Dense: a running count IS the slot number here.
            Self::Shared(v) => {
                let mut slot = 0;
                v.retain(|position| {
                    let keep = f(slot, position);
                    slot += 1;
                    keep
                });
            }
        }
    }

    /// The live positions, in slot order, in a fresh `Owned` store with no
    /// tombstones and no undo log.
    fn dense_copy(&self) -> Self {
        let entries: Vec<_> = self.iter().cloned().map(Some).collect();
        let live = entries.len();
        Self::Owned(Slots {
            entries,
            live,
            undo: None,
            undo_seen: rustc_hash::FxHashSet::default(),
        })
    }

    /// Whether this is the contiguous `Owned` backing.
    const fn is_owned(&self) -> bool {
        matches!(self, Self::Owned(_))
    }

    /// Switch to contiguous storage, cloning if not already `Owned`.
    ///
    /// `reduce` calls this, which ALSO discharges the uniqueness requirement
    /// the old unconditional `self.positions.iter().cloned().collect()`
    /// existed for: mutating a structurally-SHARED `imbl::Vector` in place
    /// drives `imbl-sized-chunks`' copy-on-write into a use-after-free of the
    /// interned `Arc<str>` inside `Position`. Materializing into a fresh
    /// `Vec` leaves nothing shared to corrupt, at the same O(M) cost that
    /// copy already paid — and every subsequent access in the reduction is
    /// then contiguous instead of an RRB walk.
    fn make_owned(&mut self) {
        if let Self::Shared(v) = self {
            let slots: Vec<Option<Position>> = v.iter().map(|p| Some(Position::clone(p))).collect();
            let live = slots.len();
            *self = Self::Owned(Slots {
                entries: slots,
                live,
                undo: None,
                undo_seen: rustc_hash::FxHashSet::default(),
            });
        }
    }
}

impl std::ops::Index<usize> for PositionStore {
    type Output = Position;
    /// # Panics
    ///
    /// Panics if `i` names a tombstone. Every index in circulation comes from
    /// [`PositionStore::iter_slots`] or [`PositionStore::push_slot`], which
    /// only ever report live slots, and no reduction removes a lot and then
    /// re-reads it — so reaching a tombstone means slot numbers and the store
    /// have desynchronised, and a wrong-lot read is worse than a panic.
    fn index(&self, i: usize) -> &Position {
        match self {
            Self::Owned(v) => v.entries[i]
                .as_ref()
                .expect("slot index names a live position, not a tombstone"),
            Self::Shared(v) => &v[i],
        }
    }
}

impl std::ops::IndexMut<usize> for PositionStore {
    /// # Panics
    ///
    /// As [`Index::index`](std::ops::Index::index).
    fn index_mut(&mut self, i: usize) -> &mut Position {
        match self {
            Self::Owned(v) => {
                // Capture BEFORE the caller writes through the returned
                // reference — afterwards the prior value is gone.
                v.record(i);
                v.entries[i]
                    .as_mut()
                    .expect("slot index names a live position, not a tombstone")
            }
            // The lot is copied only when a snapshot still holds it.
            Self::Shared(v) => Arc::make_mut(&mut v[i]),
        }
    }
}

impl FromIterator<Position> for PositionStore {
    fn from_iter<I: IntoIterator<Item = Position>>(iter: I) -> Self {
        let slots: Vec<Option<Position>> = iter.into_iter().map(Some).collect();
        let live = slots.len();
        Self::Owned(Slots {
            entries: slots,
            live,
            undo: None,
            undo_seen: rustc_hash::FxHashSet::default(),
        })
    }
}

// Serialized as a plain sequence, identical for both backings — the wire
// format does not encode which representation happens to be in use, and a
// round-trip always lands in `Owned` (deserialization is followed by
// `rebuild_index`, and a freshly-loaded inventory is about to be mutated far
// more often than snapshotted).
impl Serialize for PositionStore {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

impl<'de> Deserialize<'de> for PositionStore {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::Owned(Slots::from_live(Vec::<Position>::deserialize(
            deserializer,
        )?)))
    }
}

/// An inventory is a collection of positions.
///
/// It tracks all positions for an account and supports booking operations
/// for adding and reducing positions.
///
/// # Examples
///
/// ```
/// use rustledger_core::{Inventory, Position, Amount, Cost, BookingMethod};
/// use rustledger_core::dec;
///
/// let mut inv = Inventory::new();
///
/// // Add a simple position
/// inv.add(Position::simple(Amount::new(dec!(100), "USD")));
/// assert_eq!(inv.units("USD"), dec!(100));
///
/// // Add a position with cost
/// let cost = Cost::new(dec!(150.00), "USD");
/// inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost));
/// assert_eq!(inv.units("AAPL"), dec!(10));
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
// Serde validates the required positions and numbers before we rebuild derived indexes.
#[serde(from = "InventoryWire")]
pub struct Inventory {
    /// Positions, in whichever backing suits this inventory's use — see
    /// [`PositionStore`]. Contiguous (`Owned`) by default, which is what
    /// booking wants; structurally shared (`Shared`) for the BQL running
    /// balances that are cloned once per output row.
    ///
    /// The notes below describe the SHARED backing, and are why it still
    /// exists:
    /// This is the critical property for JOURNAL-style row-per-snapshot
    /// patterns in BQL (issue #1086): N nested snapshots cost O(base + Σ
    /// deltas) memory instead of O(N · base), and the per-row clone cost
    /// drops from O(positions) to O(1).
    ///
    /// The trade is real: booking and BQL aggregator mutations pay an
    /// O(log N) tree walk vs `Vec`'s amortized O(1) push. Measured impact
    /// scales with inventory size M: +85 ns/op at M=10, +1.6 µs/op at
    /// M=100, +19 µs/op at M=500 (criterion `reduce_fifo/*`). For typical
    /// small-M ledgers the overhead is sub-millisecond per `rledger
    /// check`; the users who feel it are users with very large inventories,
    /// the same users who hit the JOURNAL OOM today.
    ///
    /// `rkyv` derives were dropped because (a) `imbl::Vector` has no `rkyv`
    /// impl and (b) no code path currently archives an `Inventory`
    /// (confirmed in the `SmallVec` experiment for #1069). Pre-1.0 break;
    /// downstream callers archiving `Inventory` directly will need to
    /// archive `Vec<Position>` themselves. Serde wire format is unchanged
    /// (sequence-typed, identical for both backings).
    positions: PositionStore,
    /// Index for O(1) lookup of simple positions (no cost) by currency.
    /// Maps currency to position index in the `positions` vector.
    /// Cache of total units per currency for O(1) `units()` lookups.
    /// Updated incrementally on `add()` and `reduce()`.
    /// Not serialized - rebuilt on demand.
    #[serde(skip)]
    units_cache: FxHashMap<crate::Currency, CurrencyStats>,
    /// Cost-bearing lots grouped by what a cost spec matches them on, so a
    /// reduction naming an explicit per-unit cost finds its candidates instead
    /// of comparing against every lot.
    ///
    /// That comparison was the last superlinear term in the pipeline:
    /// `CostSpec::matches` ran once per lot per reduction and grew 111x for
    /// 10x the input. Slots are stable across removals — that is what the
    /// tombstoned backing buys — so the lists stay valid until compaction,
    /// which rebuilds them.
    ///
    /// Only lots WITH a cost appear. A spec that names no per-unit cost still
    /// scans, because it can match anything.
    ///
    /// Persistent on the `Shared` store, so cloning a snapshot stays O(1)
    /// (#2388) — see [`CostIndex`].
    /// Not serialized - rebuilt on demand, like the caches above.
    #[serde(skip)]
    cost_index: CostIndex,

    /// EVERY lot per units-currency, in the order FIFO consumes them: lot date
    /// ascending, ties broken by slot ascending.
    ///
    /// Cost-LESS lots are in here too, and deliberately. NONE's drain
    /// (`LotScope::Any`) walks this index and can take one; an index holding
    /// only cost-bearing lots chose a different lot than the scan it replaced,
    /// which is what the scan-equivalence test caught. Every booking method
    /// skips them in the walk: a cost spec, even `{}`, matches only lots held
    /// at cost (#2396). `cost_index` is the map keyed on cost;
    /// this one is keyed on nothing but the commodity.
    ///
    /// `cost_index` cannot serve an under-specified spec — a bare `{}` names
    /// no cost to key on — so ordered selection scanned every slot instead,
    /// once per reduction. Walking this list stops as soon as the reduction is
    /// covered, so the common single-lot sale touches one entry (#2083).
    ///
    /// Same safety asymmetry as `cost_index`: a STALE entry is harmless
    /// because the walk re-checks liveness, sign and the spec, while a MISSING
    /// entry hides a lot the reduction should have seen. Insertion is at the
    /// single `add` site; removal rides on `cost_index_remove`.
    /// Not serialized - rebuilt on demand, like the caches above.
    /// `None` until ordered selection asks for it: boxed so an inventory that
    /// never needs one carries a pointer rather than a map. The map itself is
    /// three words plus its allocation, on a type that is created per account
    /// and cloned per BQL output row.
    #[serde(skip)]
    ordered_index: Option<Box<OrderedIndex>>,
    /// `cost_index` is neither built nor maintained, and every lookup that
    /// would use it scans instead.
    ///
    /// Set only by [`Self::detached_snapshot`], for values that are read far
    /// more than they are changed (a BQL row's `account_balance`), where the
    /// index would be most of the memory (#2383). Explicit rather than "the
    /// map is empty", because an empty map is also a legitimately complete
    /// index, and `add` must not start filling in a partial one that a lookup
    /// would then trust.
    #[serde(skip)]
    indexless: bool,
    /// Whether an undo log is open. Not serialized; a transaction never spans
    /// a round trip.
    #[serde(skip)]
    undo_open: bool,
    /// Debug-only copy taken at `begin_undo`, compared against the restored
    /// inventory to prove the log covered every mutation.
    #[cfg(debug_assertions)]
    #[serde(skip)]
    undo_witness: Option<Box<Self>>,
    /// The open scratch session, if any: see [`Self::begin_scratch`].
    #[serde(skip)]
    scratch: Option<Box<ScratchLog>>,
}

/// Verify mode: a compaction inside a scratch session, which would renumber
/// slots the session's log refers to (`Inventory::compact_if_sparse`).
#[cold]
#[inline(never)]
fn compaction_in_session() -> ! {
    crate::fast_paths::diverged(
        crate::fast_paths::FastPath::StrictScratch,
        format_args!(
            "compact_if_sparse would renumber slots the open scratch session's log refers to"
        ),
    )
}

/// What a scratch session ([`Inventory::begin_scratch`]) changed in an
/// inventory's DERIVED state, so [`Inventory::end_scratch`] can put back
/// exactly what was there. The positions are logged by the
/// backing's own undo log ([`Slots`]), which `apply` already relies on.
///
/// Exactly, not equivalently: the scratch session runs on the engine's live
/// inventory where a throwaway copy used to, so the inventory that comes out
/// must be the one that went in, down to the scale of a cached total and the
/// order of an index. Rebuilding the caches instead (what `rollback_undo`
/// does on its failure path) is O(lots), which is the copy this replaces, and
/// a rebuilt running total need not carry the incremental one's scale.
#[derive(Debug, Clone, Default)]
struct ScratchLog {
    /// Applied in reverse by `end_scratch`. An entry may name what an earlier
    /// one already captured; reverse order applies the earliest capture last,
    /// so it wins, as in `Slots::rollback_undo`.
    undo: Vec<ScratchUndo>,
    /// The inventory as it was at `begin_scratch`, compared field by field
    /// against the restored one, so a mutation path that bypasses the log
    /// fails the test that reaches it. Taken when the drift guards run
    /// (every debug build, and verify mode: `crate::fast_paths::checking`).
    witness: Option<Box<Inventory>>,
}

/// One entry of a [`ScratchLog`]: the prior value of one piece of derived
/// state, captured before a scratch mutation changed it.
#[derive(Debug, Clone)]
enum ScratchUndo {
    /// `units_cache[currency]` as it was (`None`: absent).
    Stats(crate::Currency, Option<CurrencyStats>),
    /// A `cost_index` bucket as it was, under the key object the map held
    /// (`None`: absent).
    Bucket(CostKey, Option<CostSlots>),
    /// `cost_index.by_cost_currency` as it was; small, and order-sensitive.
    CostCurrencies(SmallVec<[(crate::Currency, u32); 1]>),
    /// `slot` was removed from position `at` of the currency's ordered list.
    OrderedRemoved {
        currency: crate::Currency,
        at: usize,
        slot: usize,
    },
    /// A slot was inserted at position `at` of the currency's ordered list,
    /// `created` when the list did not exist before.
    OrderedInserted {
        currency: crate::Currency,
        at: usize,
        created: bool,
    },
    /// The whole ordered index as it was, before a (re)build replaced it.
    OrderedIndex(Option<Box<OrderedIndex>>),
    /// `units_cache` as it was, before `commit_average` recomputed it.
    UnitsCache(FxHashMap<crate::Currency, CurrencyStats>),
    /// Every derived cache as it was, before a wholesale rebuild replaced it.
    Whole {
        units_cache: FxHashMap<crate::Currency, CurrencyStats>,
        cost_index: CostIndex,
        ordered_index: Option<Box<OrderedIndex>>,
    },
}

/// The order a booking method consumes lots in.
///
/// One inventory needs one ordering, because an account has one booking
/// method — so this is stored alongside the index rather than a second index
/// being kept in step with the first.
/// What makes two lots interchangeable: every attribute the model records.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LotOrder {
    /// Oldest lot first, which is what FIFO takes.
    Date,
    /// Newest lot first, which is what LIFO takes.
    DateDescending,
    /// Most expensive lot first, which is what HIFO takes.
    CostDescending,
    /// The order the lots were added in (slot order: a new lot takes the
    /// next slot, and removal leaves a tombstone, so slots never reorder).
    /// No method consumes lots in it; it is the order a STRICT reduction
    /// that takes every matching lot lists them in, as beancount lists the
    /// positions of its insertion-ordered inventory.
    Slot,
}

/// The sort key `order_key` produces for a slot.
///
/// One `LotOrder` drives a whole sort, so keys of different variants are never
/// compared with each other; the derived `Ord` comparing discriminants first
/// is therefore unreachable, not load-bearing.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum OrderKey<'a> {
    /// Oldest first. `None` sorts before `Some`, so date-less lots lead.
    Date(
        Option<crate::NaiveDate>,
        crate::ExecutionOrder<&'a crate::LotOrigin>,
    ),
    /// Newest first, date-less lots last.
    DateDescending(
        Reverse<(
            Option<crate::NaiveDate>,
            crate::ExecutionOrder<&'a crate::LotOrigin>,
        )>,
    ),
    /// Most expensive first.
    CostDescending(Number),
    /// Every lot alike, so the slot tiebreak alone orders them.
    Slot,
}

/// Lots per units-currency, in the order some booking method consumes them.
#[derive(Debug, Clone)]
pub(super) struct OrderedIndex {
    /// Which ordering `by_currency` is sorted in.
    order: LotOrder,
    /// Slots per units-currency, sorted by `order` then slot ascending.
    ///
    /// No tiebreak beyond the slot is needed: `add` stores interchangeable
    /// lots as ONE position (#2118), so a group has one slot rather than
    /// several needing to be kept adjacent.
    ///
    /// A deque because the ends are where the work is. Every ordered method
    /// walks forward and consumes the FRONT (a descending method reverses its
    /// key, never the walk), and a new lot lands at the back (FIFO) or the
    /// front (LIFO, whose newest lot sorts first). A `Vec` shifted every
    /// other entry on each front removal or insertion, so a FIFO account that
    /// drained its oldest lot once per sale paid O(lots) per sale: 4,000 to
    /// 16,000 transactions grew 15.7x in `cost_index_remove` alone (#2604).
    /// A removal from the middle (a sale naming one lot's cost) shifts the
    /// shorter side.
    by_currency: FxHashMap<crate::Currency, VecDeque<usize>>,
}

/// What [`Inventory::cost_index`] groups lots by: the units they are held in,
/// and the per-unit cost a spec would name to select them.
type CostKey = (crate::Currency, Number, crate::Currency);

/// The slots of one [`CostKey`] bucket, in slot order.
type CostSlots = SmallVec<[usize; 2]>;

/// [`Inventory::cost_index`], in the representation its position store
/// wants: a plain hash map for the `Owned` store that books, a persistent one
/// for the `Shared` store that BQL clones once per output row.
///
/// Both are COMPLETE maps of every cost-bearing lot, and every reader treats
/// them the same. Only the cost of a clone differs. The shared store exists
/// so that cloning the running `balance` is O(1) (#1086); an `FxHashMap`
/// beside it copied every entry on every clone, which put O(rows x lots)
/// straight back: 2,000 lots took 0.5 GB and 8,000 took 7.6 GB, growing 4x
/// per doubling (#2388). `imbl`'s map clones in O(1) and an insert copies only
/// the path to the changed entry, so successive snapshots share the rest.
///
/// An incomplete index is not an option for the shared store: `add` finds its
/// merge target through this map, so leaving lots out of it stops them
/// merging, and the reductions that trust it miss them.
#[derive(Debug, Clone, Default)]
struct CostIndex {
    map: CostMap,
    /// How many slots `map` holds per COST currency, for
    /// [`Inventory::sole_cost_currency`] (#2604).
    ///
    /// Kept here, beside the map, so it moves in step by construction: it is
    /// changed only where `map` gains or loses a slot. It inherits the map's
    /// asymmetry: a slot whose lot has since become empty may still be
    /// counted (a superset, which the reader allows for), while every lot the
    /// map holds is counted. One inline entry: an account holds its lots in
    /// one cost currency almost always, so a shared snapshot's per-row clone
    /// stays allocation-free, and every inventory grows by as little as it
    /// can (it is a field of each account's inventory, cloned per BQL row).
    by_cost_currency: SmallVec<[(crate::Currency, u32); 1]>,
}

/// The map half of [`CostIndex`], in the representation the position store
/// wants.
#[derive(Debug, Clone)]
enum CostMap {
    /// For the `Owned` store.
    Owned(FxHashMap<CostKey, CostSlots>),
    /// For the `Shared` store.
    Shared(
        imbl::GenericHashMap<
            CostKey,
            CostSlots,
            rustc_hash::FxBuildHasher,
            imbl::shared_ptr::DefaultSharedPtr,
        >,
    ),
}

impl Default for CostMap {
    fn default() -> Self {
        Self::Owned(FxHashMap::default())
    }
}

impl CostIndex {
    /// An empty index in the representation `store` wants.
    fn for_store(store: &PositionStore) -> Self {
        Self {
            map: if store.is_owned() {
                CostMap::default()
            } else {
                CostMap::Shared(imbl::GenericHashMap::default())
            },
            by_cost_currency: SmallVec::new(),
        }
    }

    fn get(&self, key: &CostKey) -> Option<&CostSlots> {
        match &self.map {
            CostMap::Owned(m) => m.get(key),
            CostMap::Shared(m) => m.get(key),
        }
    }

    /// Record `slot` under `key`, after the slots already there.
    /// The bucket of `key` with the key object the map holds, which may carry
    /// a different scale than `key` for the same value.
    fn get_key_value(&self, key: &CostKey) -> Option<(&CostKey, &CostSlots)> {
        match &self.map {
            CostMap::Owned(m) => m.get_key_value(key),
            CostMap::Shared(m) => m.get_key_value(key),
        }
    }

    /// Put back a bucket captured by `Inventory::scratch_record_bucket`:
    /// `prior` under the key object it was held by, or no bucket at all.
    fn restore_bucket(&mut self, key: CostKey, prior: Option<CostSlots>) {
        match &mut self.map {
            CostMap::Owned(m) => match prior {
                Some(slots) => match m.get_mut(&key) {
                    Some(held) => *held = slots,
                    None => {
                        m.insert(key, slots);
                    }
                },
                None => {
                    m.remove(&key);
                }
            },
            CostMap::Shared(m) => match prior {
                Some(slots) => {
                    m.insert(key, slots);
                }
                None => {
                    m.remove(&key);
                }
            },
        }
    }

    fn push(&mut self, key: CostKey, slot: usize) {
        self.count_cost_currency(&key.2, 1);
        match &mut self.map {
            CostMap::Owned(m) => m.entry(key).or_default().push(slot),
            CostMap::Shared(m) => m.entry(key).or_default().push(slot),
        }
    }

    /// Drop `slot` from `key`'s bucket, and the bucket once it is empty.
    fn remove_slot(&mut self, key: &CostKey, slot: usize) {
        let removed_and_emptied = match &mut self.map {
            CostMap::Owned(m) => m.get_mut(key).map(|slots| {
                let before = slots.len();
                slots.retain(|s| *s != slot);
                (before - slots.len(), slots.is_empty())
            }),
            CostMap::Shared(m) => m.get_mut(key).map(|slots| {
                let before = slots.len();
                slots.retain(|s| *s != slot);
                (before - slots.len(), slots.is_empty())
            }),
        };
        let Some((removed, emptied)) = removed_and_emptied else {
            return;
        };
        if removed > 0 {
            self.count_cost_currency(&key.2, -(removed as i64));
        }
        if emptied {
            match &mut self.map {
                CostMap::Owned(m) => {
                    m.remove(key);
                }
                CostMap::Shared(m) => {
                    m.remove(key);
                }
            }
        }
    }

    /// Adjust the slot count of cost currency `currency` by `delta`, dropping
    /// the entry at zero so the list names only currencies the map holds.
    fn count_cost_currency(&mut self, currency: &crate::Currency, delta: i64) {
        match self
            .by_cost_currency
            .iter()
            .position(|(held, _)| held == currency)
        {
            Some(at) => {
                let count = &mut self.by_cost_currency[at].1;
                *count = u32::try_from(i64::from(*count) + delta).unwrap_or(0);
                if *count == 0 {
                    self.by_cost_currency.remove(at);
                }
            }
            None => {
                if let Ok(count) = u32::try_from(delta)
                    && count > 0
                {
                    self.by_cost_currency.push((currency.clone(), count));
                }
            }
        }
    }

    /// Every cost currency at least one indexed slot is held in.
    fn cost_currencies(&self) -> impl ExactSizeIterator<Item = &crate::Currency> {
        self.by_cost_currency.iter().map(|(currency, _)| currency)
    }

    fn len(&self) -> usize {
        match &self.map {
            CostMap::Owned(m) => m.len(),
            CostMap::Shared(m) => m.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The same entries as a plain hash map, for a store that has just become
    /// `Owned`. O(entries), which the store's own conversion already pays.
    fn make_owned(&mut self) {
        if let CostMap::Shared(m) = &self.map {
            let owned: FxHashMap<CostKey, CostSlots> =
                m.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            self.map = CostMap::Owned(owned);
        }
    }
}

/// The key for `position`, if it carries a cost.
fn cost_key(position: &Position) -> Option<CostKey> {
    position.cost.as_ref().map(|cost| {
        (
            position.units.currency.clone(),
            cost.number.clone(),
            cost.currency.clone(),
        )
    })
}

/// Everything cached per currency: the running unit total, and the per-bucket
/// position counts that make [`Inventory::is_reduced_by`] O(1).
///
/// Deliberately ONE map rather than two. `add` already did a `get` plus an
/// `insert` on the units cache, and hanging a second map off the same key
/// added a third hash of an interned string per posting — which measured as a
/// 4% regression on the cost-spec-free `simple` profiling shape, wiping out
/// part of what the index bought on `investment`. Folded in here, the counts
/// ride along on a lookup that was already happening.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CurrencyStats {
    /// Running total of units across every lot of this currency.
    total: Number,
    /// More than one costless slot holds this currency.
    split: bool,
    /// Position counts by (sign, cost-bearing) bucket.
    counts: SignCounts,
    /// Merge target for a costless addition. Recombine split balances first.
    simple_slot: Option<usize>,
}

/// How many positions of a currency fall in each (sign, cost-bearing) bucket.
///
/// Buckets keyed on `Number::is_sign_positive`, which is the predicate
/// [`Inventory::is_reduced_by`] uses. A lot whose units are zero is in no
/// bucket: it holds nothing, so nothing can reduce it. Beancount never keeps
/// one at all. Counting it as positive made a sale after a same-cost short and
/// buy-back netted to zero read as a reduction of the empty lot, which then
/// failed with `No matching lot` (#2378).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SignCounts {
    /// Cost-bearing lots whose units are sign-positive.
    cost_positive: u32,
    /// Cost-bearing lots whose units are sign-negative.
    cost_negative: u32,
    /// Cost-less lots whose units are sign-positive.
    simple_positive: u32,
    /// Cost-less lots whose units are sign-negative.
    simple_negative: u32,
}

impl SignCounts {
    /// Count of positions in the bucket opposite to `units_is_positive`.
    const fn opposite(self, units_is_positive: bool, scope: ReductionScope) -> u32 {
        let (cost, simple) = if units_is_positive {
            (self.cost_negative, self.simple_negative)
        } else {
            (self.cost_positive, self.simple_positive)
        };
        match scope {
            // Saturating, not `+`: these are counts of lots and a wrap would
            // read as "no matching lot", which books a reduction as an
            // augmentation and duplicates the lot. Saturation errs the other
            // way, and `> 0` is all the caller asks.
            ReductionScope::AllPositions => cost.saturating_add(simple),
            ReductionScope::CostBearingOnly => cost,
        }
    }

    /// Lot counts by sign, across both the cost-bearing and cost-less
    /// buckets.
    ///
    /// A zero lot is in neither count; it contributes no magnitude, so
    /// leaving it out cannot loosen a bound.
    const fn by_sign(self) -> (u32, u32) {
        (
            self.cost_positive.saturating_add(self.simple_positive),
            self.cost_negative.saturating_add(self.simple_negative),
        )
    }

    /// `delta` is `i32` rather than `i64` so it feeds `saturating_add_signed`
    /// directly. The earlier `i64` version ended in `try_into().unwrap_or(0)`,
    /// which turns a caller mistake into a silent no-op — the one outcome that
    /// leaves the counts wrong with nothing to show for it.
    fn bump(&mut self, has_cost: bool, units: Number, delta: i32) {
        debug_assert!(
            delta == 1 || delta == -1,
            "counts move one lot at a time; {delta} means a caller lost track",
        );
        if units.is_zero() {
            return;
        }
        let slot = match (has_cost, units.is_sign_positive()) {
            (true, true) => &mut self.cost_positive,
            (true, false) => &mut self.cost_negative,
            (false, true) => &mut self.simple_positive,
            (false, false) => &mut self.simple_negative,
        };
        // Saturating: an under-count can only make `is_reduced_by` answer
        // "not a reduction" and fall back to augmentation, where a wrapped
        // u32 would claim billions of matching lots.
        *slot = slot.saturating_add_signed(delta);
    }
}

/// Deserialization shape for [`Inventory`]: the persisted field only.
///
/// Exists so `From` can rebuild the derived caches — see the note on
/// `Inventory`. Kept private; the wire format is unchanged (a struct with a
/// `positions` sequence), so this is not a compatibility break.
#[derive(Deserialize)]
struct InventoryWire {
    // NOT `#[serde(default)]`. The derive this replaces made `positions`
    // required, so `{}` was `Err("missing field `positions`")`; defaulting it
    // would quietly accept a malformed payload as an empty inventory.
    positions: Vector<Position>,
}

impl From<InventoryWire> for Inventory {
    fn from(wire: InventoryWire) -> Self {
        let mut inv = Self {
            positions: PositionStore::Owned(Slots::from_live(wire.positions.into_iter().collect())),
            ..Self::default()
        };
        inv.rebuild_index();
        inv
    }
}

impl PartialEq for Inventory {
    fn eq(&self, other: &Self) -> bool {
        // Only compare positions, not the index (which is derived data)
        self.positions.iter().eq(other.positions.iter())
    }
}

impl Eq for Inventory {}

impl Inventory {
    /// Create an empty inventory.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Iterate over all positions.
    ///
    /// Previously returned `&[Position]`; now returns an iterator
    /// because the underlying storage is a tree-based persistent
    /// vector (`imbl::Vector`) that doesn't expose a contiguous slice.
    /// Most callers already iterate — for callers that need
    /// random-access / indexed / `.len()` slice semantics, see
    /// [`Self::position_list`].
    pub fn positions(&self) -> impl Iterator<Item = &Position> + '_ {
        self.positions.iter()
    }

    /// Materialize all positions as a `Vec<&Position>` for slice-style
    /// access (indexing, `.len()`, `.first()`, `.is_empty()`).
    ///
    /// Allocates `O(N)` pointers per call. Callers that only iterate
    /// once should use [`Self::positions`] instead — this is for code
    /// paths that need slice semantics.
    #[must_use]
    pub fn position_list(&self) -> Vec<&Position> {
        self.positions.iter().collect()
    }

    /// Drop tombstones once they outnumber live lots, so slots stay within 2x
    /// the real position count and iteration cannot degrade toward "every lot
    /// this account ever held".
    ///
    /// Renumbers slots, so it must not run while an undo log is open or while
    /// any caller holds a slot index. The engine calls it after a transaction
    /// commits, which is the one moment both hold.
    ///
    /// Amortized: each compaction is O(slots) but halves them, so the cost per
    /// removed lot is constant.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if an undo log is open.
    pub fn compact_if_sparse(&mut self) {
        debug_assert!(
            !self.undo_open && self.scratch.is_none(),
            "compact_if_sparse would renumber slots the open undo log refers to",
        );
        if self.positions.dead() > self.positions.len() {
            // Verify mode: only a compaction renumbers slots, so only one is
            // checked (debug builds refuse the call itself, above).
            if self.scratch.is_some() && crate::fast_paths::verifying() {
                compaction_in_session();
            }
            self.positions.compact_slots();
            self.rebuild_index();
        }
    }

    /// Begin recording an undo log so a failed transaction can be reverted
    /// without having copied this inventory.
    ///
    /// `apply` used to snapshot every touched account with `Inventory::clone`.
    /// That was written when the backing was `imbl::Vector` and the clone was
    /// O(1); since #2056 booking's backing is owned, so it became O(lots) per
    /// touched account per transaction — the largest superlinear term left in
    /// the pipeline, worth 56% of a 20,000-transaction `investment` run.
    ///
    /// A reduction touches one or two lots. Recording those is proportional to
    /// what changed instead of to what the account holds.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if a log is already open — nesting would make
    /// "restore to the start" ambiguous.
    pub fn begin_undo(&mut self) {
        debug_assert!(
            !self.undo_open,
            "begin_undo called twice without commit or rollback",
        );
        debug_assert!(
            self.scratch.is_none(),
            "begin_undo inside a scratch session: both would own the backing's log",
        );
        // Recording only exists on the owned backing. A shared inventory would
        // set `undo_open` while capturing nothing, and rollback would then
        // restore nothing while reporting success — silent corruption rather
        // than a visible failure.
        //
        // Unreachable today: `BookingEngine` populates its map solely through
        // `entry().or_default()`, which is owned, and accepts no inventory from
        // outside. Asserted so it stays that way.
        debug_assert!(
            matches!(self.positions, PositionStore::Owned(_)),
            "begin_undo on a shared inventory would record nothing and roll \
             back nothing",
        );
        self.undo_open = true;
        #[cfg(debug_assertions)]
        {
            // The log is only as good as its coverage of the mutation paths.
            // Recording lives in the backing's primitives, which is complete by
            // construction today — this keeps it honest if that ever stops
            // being true, at a cost paid only in debug builds.
            self.undo_witness = Some(Box::new(self.clone_for_witness()));
        }
        self.positions.begin_undo();
    }

    /// Whether an undo log is currently open.
    #[must_use]
    pub const fn undo_is_open(&self) -> bool {
        self.undo_open
    }

    /// Discard the log — the transaction committed.
    pub fn commit_undo(&mut self) {
        self.undo_open = false;
        #[cfg(debug_assertions)]
        {
            self.undo_witness = None;
        }
        self.positions.commit_undo();
    }

    /// Restore this inventory to its state at [`Self::begin_undo`].
    ///
    /// Rebuilds the derived caches wholesale rather than unwinding them: this
    /// is the failure path, so being obviously right beats being fast.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if the result differs from a witness copy taken
    /// at `begin_undo` — that means a mutation path bypassed the log.
    pub fn rollback_undo(&mut self) {
        self.undo_open = false;
        self.positions.rollback_undo();
        self.rebuild_index();
        #[cfg(debug_assertions)]
        {
            if let Some(witness) = self.undo_witness.take() {
                let restored: Vec<&Position> = self.positions.iter().collect();
                let expected: Vec<&Position> = witness.positions.iter().collect();
                assert_eq!(
                    restored, expected,
                    "rollback did not restore the inventory: some mutation path \
                     did not go through the backing's primitives, so the undo \
                     log missed it",
                );
            }
        }
    }

    /// Open a scratch session: reductions made until [`Self::end_scratch`] are
    /// undone by it EXACTLY, derived state included, in time proportional to
    /// what they touched. Returns `false`, opening nothing, when this
    /// inventory cannot host one; the caller then works on a copy instead.
    ///
    /// This is how booking previews a transaction with several reducing
    /// postings on one account, where each posting must see what the earlier
    /// ones took. It used to reduce a full copy of the account and discard
    /// it, which is O(lots) per such transaction: on a STRICT ledger, where a
    /// sale names one posting per lot it takes, the copy was a third of
    /// `rledger check`. The session gives the same answers from the live
    /// inventory, because nothing else can observe it while it is open.
    ///
    /// Only reductions ([`Self::reduce`], [`Self::reduce_among`]) and adds are
    /// covered. Compaction does not run inside a session, as it does not run
    /// under `begin_undo`: it renumbers slots the log refers to. A copy
    /// reducing in its place could compact itself, which renumbers the lots
    /// but keeps their order, the only thing a reduction reads of a slot
    /// number.
    ///
    /// Unavailable on a `Shared` store, which keeps no undo log, and while an
    /// undo log or another session is open.
    pub fn begin_scratch(&mut self) -> bool {
        if self.undo_open || self.scratch.is_some() || !self.positions.is_owned() {
            return false;
        }
        let witness = crate::fast_paths::checking().then(|| Box::new(self.clone_for_witness()));
        self.positions.begin_undo();
        self.scratch = Some(Box::new(ScratchLog {
            undo: Vec::new(),
            witness,
        }));
        true
    }

    /// Close the scratch session opened by [`Self::begin_scratch`], putting
    /// back exactly the inventory it started from. A no-op when none is open.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if the restored inventory differs from the one
    /// the session started from in any field, derived caches included: that
    /// means a mutation path bypassed the log.
    pub fn end_scratch(&mut self) {
        let Some(log) = self.scratch.take() else {
            return;
        };
        self.positions.rollback_undo();
        for entry in log.undo.into_iter().rev() {
            match entry {
                ScratchUndo::Stats(currency, prior) => match prior {
                    Some(stats) => match self.units_cache.get_mut(&currency) {
                        Some(held) => *held = stats,
                        None => {
                            self.units_cache.insert(currency, stats);
                        }
                    },
                    None => {
                        self.units_cache.remove(&currency);
                    }
                },
                ScratchUndo::Bucket(key, prior) => self.cost_index.restore_bucket(key, prior),
                ScratchUndo::CostCurrencies(prior) => self.cost_index.by_cost_currency = prior,
                ScratchUndo::OrderedRemoved { currency, at, slot } => {
                    if let Some(index) = self.ordered_index.as_mut() {
                        index
                            .by_currency
                            .entry(currency)
                            .or_default()
                            .insert(at, slot);
                    }
                }
                ScratchUndo::OrderedInserted {
                    currency,
                    at,
                    created,
                } => {
                    if let Some(index) = self.ordered_index.as_mut()
                        && let Some(slots) = index.by_currency.get_mut(&currency)
                    {
                        slots.remove(at);
                        if created {
                            index.by_currency.remove(&currency);
                        }
                    }
                }
                ScratchUndo::OrderedIndex(prior) => self.ordered_index = prior,
                ScratchUndo::UnitsCache(prior) => self.units_cache = prior,
                ScratchUndo::Whole {
                    units_cache,
                    cost_index,
                    ordered_index,
                } => {
                    self.units_cache = units_cache;
                    self.cost_index = cost_index;
                    self.ordered_index = ordered_index;
                }
            }
        }
        if let Some(witness) = log.witness {
            self.check_restored(&witness);
        }
    }

    /// `end_scratch`'s drift guard: the restored inventory is `witness`, the
    /// one the session started from, in every field. Out of line, so
    /// `end_scratch` stays small.
    #[cold]
    #[inline(never)]
    fn check_restored(&self, witness: &Self) {
        crate::verify_assert_eq!(
            crate::fast_paths::FastPath::StrictScratch,
            self.debug_state(),
            witness.debug_state(),
            "end_scratch did not restore the inventory: some mutation path \
             bypassed the scratch log",
        );
    }

    /// Record, inside a scratch session, the prior value of some derived
    /// state about to change. Builds nothing outside one.
    ///
    /// Inline, so outside a session (every `add` and reduction of every
    /// ledger) it costs one test; the recording itself is out of line.
    #[inline]
    fn scratch_record(&mut self, entry: impl FnOnce(&Self) -> ScratchUndo) {
        if self.scratch.is_some() {
            self.scratch_push(entry(self));
        }
    }

    #[cold]
    #[inline(never)]
    fn scratch_push(&mut self, entry: ScratchUndo) {
        if let Some(log) = self.scratch.as_mut() {
            log.undo.push(entry);
        }
    }

    /// [`Self::scratch_record`] for `units_cache[currency]`.
    #[inline]
    fn scratch_record_stats(&mut self, currency: &crate::Currency) {
        if self.scratch.is_some() {
            self.scratch_record_stats_cold(currency);
        }
    }

    #[cold]
    #[inline(never)]
    fn scratch_record_stats_cold(&mut self, currency: &crate::Currency) {
        self.scratch_record(|inv| {
            ScratchUndo::Stats(currency.clone(), inv.units_cache.get(currency).cloned())
        });
    }

    /// [`Self::scratch_record`] for the `cost_index` bucket of `key`, and the
    /// per-cost-currency counts a push or removal there also moves.
    #[inline]
    fn scratch_record_bucket(&mut self, key: &CostKey) {
        if self.scratch.is_some() {
            self.scratch_record_bucket_cold(key);
        }
    }

    #[cold]
    #[inline(never)]
    fn scratch_record_bucket_cold(&mut self, key: &CostKey) {
        self.scratch_record(|inv| {
            let (key, prior) = match inv.cost_index.get_key_value(key) {
                Some((held, slots)) => (held.clone(), Some(slots.clone())),
                None => (key.clone(), None),
            };
            ScratchUndo::Bucket(key, prior)
        });
        self.scratch_record(|inv| {
            ScratchUndo::CostCurrencies(inv.cost_index.by_cost_currency.clone())
        });
    }

    /// Everything a scratch session must restore, rendered so that a scale
    /// (`1.00` against `1`) or an index order counts as a difference. For
    /// `end_scratch`'s witness, when the drift guards run.
    fn debug_state(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        match &self.positions {
            PositionStore::Owned(v) => {
                let _ = write!(out, "live {} entries {:?}", v.live, v.entries);
            }
            PositionStore::Shared(v) => {
                let _ = write!(out, "shared {v:?}");
            }
        }
        let mut stats: Vec<String> = self
            .units_cache
            .iter()
            .map(|(currency, stats)| format!("{currency:?}={stats:?}"))
            .collect();
        stats.sort();
        let mut buckets: Vec<String> = match &self.cost_index.map {
            CostMap::Owned(m) => m.iter().map(|(k, v)| format!("{k:?}={v:?}")).collect(),
            CostMap::Shared(m) => m.iter().map(|(k, v)| format!("{k:?}={v:?}")).collect(),
        };
        buckets.sort();
        let _ = write!(
            out,
            " stats {stats:?} buckets {buckets:?} by_cost_currency {:?}",
            self.cost_index.by_cost_currency
        );
        if let Some(index) = &self.ordered_index {
            let mut lists: Vec<String> = index
                .by_currency
                .iter()
                .map(|(currency, slots)| format!("{currency:?}={slots:?}"))
                .collect();
            lists.sort();
            let _ = write!(out, " ordered {:?} {lists:?}", index.order);
        }
        out
    }

    /// A copy for a drift guard's witness (the rollback's, the scratch
    /// session's, the kept cost index's).
    #[cold]
    #[inline(never)]
    fn clone_for_witness(&self) -> Self {
        let mut copy = self.clone();
        #[cfg(debug_assertions)]
        {
            copy.undo_witness = None;
        }
        copy.undo_open = false;
        copy.scratch = None;
        copy
    }

    /// Rewrite the positions wholesale, then rebuild every derived cache.
    ///
    /// Replaces the old `positions_mut`, which handed out `&mut Vec<Position>`
    /// directly. That is no longer possible — the backing is sparse, so the
    /// vector holds `Option<Position>` alongside a live count, and a caller
    /// writing through it could desync that count with no way to notice.
    /// It also left `units_cache` and `simple_index` describing the OLD
    /// contents, which this rebuilds for you.
    ///
    /// Pre-1.0 break: the closure sees a dense `Vec<Position>` with tombstones
    /// already dropped, and whatever it leaves becomes the inventory.
    pub fn modify_positions(&mut self, f: impl FnOnce(&mut Vec<Position>)) {
        let mut dense: Vec<Position> = self.positions.iter().cloned().collect();
        f(&mut dense);
        self.positions = PositionStore::Owned(Slots::from_live(dense));
        self.rebuild_index();
    }

    /// A compact copy of this inventory, for a value that is read far more
    /// than it is changed, such as a BQL row's `account_balance`.
    ///
    /// A plain clone of a booking inventory copies its tombstoned slots and
    /// its per-lot `cost_index`, together about 4x the positions themselves;
    /// held once per output row, that put a 20k-transaction FIFO query past
    /// 28 GB (#2383). This keeps the live positions in a dense `Owned` store
    /// and the `units_cache` that `add` and `units()` depend on, and marks the
    /// copy indexless: lot lookups scan, and `add` finds its merge target by
    /// scanning, so no index can ever be left partial. Still a complete,
    /// ordinary inventory to read, clone, `add` to or `reduce`, only slower to
    /// change.
    ///
    /// O(live lots).
    #[must_use]
    pub fn detached_snapshot(&self) -> Self {
        let mut copy = Self {
            positions: self.positions.dense_copy(),
            indexless: true,
            ..Self::default()
        };
        copy.rebuild_index();
        copy
    }

    /// An inventory whose positions are structurally SHARED.
    ///
    /// For accumulators that are cloned far more often than they are mutated
    /// — BQL's JOURNAL running balance, which emits one snapshot per output
    /// row. Cloning is O(1) and successive snapshots share structure, so N
    /// rows cost O(base + sum of deltas) instead of O(N x base) (#1086).
    ///
    /// Everything else should use [`Inventory::new`]: the default contiguous
    /// backing is what makes booking's `reduce` cheap, and `reduce` converts
    /// to it anyway.
    #[must_use]
    pub fn new_shared() -> Self {
        let positions = PositionStore::Shared(Vector::new());
        Self {
            cost_index: CostIndex::for_store(&positions),
            positions,
            ..Self::default()
        }
    }

    /// Check if inventory is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.positions.is_empty()
            || self
                .positions
                .iter()
                .all(super::position::Position::is_empty)
    }

    /// Get the number of positions (including empty ones).
    #[must_use]
    pub fn len(&self) -> usize {
        self.positions.len()
    }

    /// Get total units of a currency (ignoring cost lots).
    ///
    /// This sums all positions of the given currency regardless of cost basis.
    /// Uses an exact O(1) cached total when available.
    #[must_use]
    pub fn units(&self, currency: &str) -> Number {
        // Deserialization rebuilds the cache. A missing entry can still be summed from lots.
        self.units_cache.get(currency).map_or_else(
            || {
                // Fallback to computation if cache miss (e.g., after deserialization)
                self.positions
                    .iter()
                    .filter(|p| p.units.currency == currency)
                    .map(|p| p.units.number.clone())
                    .sum()
            },
            |stats| stats.total.clone(),
        )
    }

    /// Get all currencies in this inventory: those of its non-empty
    /// positions, sorted.
    ///
    /// Answered from the per-currency sign counts the units cache keeps,
    /// which leave a zero lot out exactly as this leaves out an empty
    /// position. Booking asks this for every posting whose units name no
    /// currency (`-5 {}`, #2490), and walking every lot made such sales from
    /// a many-lot account O(lots) each: 1,000 / 2,000 / 4,000 lots grew 2.5x
    /// then 2.9x per doubling (#2604).
    #[must_use]
    pub fn currencies(&self) -> Vec<&str> {
        // An unbuilt cache over non-empty positions cannot answer; see
        // `is_reduced_by`.
        if self.units_cache.is_empty() && !self.positions.is_empty() {
            return self.currencies_scan();
        }
        let mut currencies: Vec<&str> = self
            .units_cache
            .iter()
            .filter(|(_, stats)| stats.counts.by_sign() != (0, 0))
            .map(|(currency, _)| currency.as_str())
            .collect();
        currencies.sort_unstable();
        debug_assert_eq!(
            currencies,
            self.currencies_scan(),
            "the cached sign counts disagree with a scan of positions",
        );
        currencies
    }

    /// The walk [`Self::currencies`] replaced: its definition, and its
    /// fallback.
    fn currencies_scan(&self) -> Vec<&str> {
        let mut currencies: Vec<&str> = self
            .positions
            .iter()
            .filter(|p| !p.is_empty())
            .map(|p| p.units.currency.as_str())
            .collect();
        currencies.sort_unstable();
        currencies.dedup();
        currencies
    }

    /// The one currency this inventory's lots are held at cost in, across
    /// every commodity it holds, or `None` for none or several.
    ///
    /// Beancount's `Inventory.cost_currencies()` when it has exactly one
    /// element; like it, an empty lot counts for nothing. Booking asks this
    /// for every `{}` sale that takes the account's cost currency (#2589), so
    /// it answers from the cost index's per-cost-currency counts instead of
    /// walking every lot. That walk, once per sale, was O(lots x sales):
    /// 1,000 lots and 333 sales grew 16x for 4x the input (#2604).
    ///
    /// The counts can include a slot whose lot has since become empty, never
    /// miss one. So one counted currency is the answer whenever any
    /// cost-bearing lot is non-empty (the sign counts say so in O(currencies)),
    /// and several counted currencies fall back to the walk, which decides.
    #[must_use]
    pub fn sole_cost_currency(&self) -> Option<crate::Currency> {
        // Same gates as the other index readers: `indexless` has no counts,
        // an unbuilt cache over non-empty positions cannot be trusted, and an
        // empty map scans as the harmless direction.
        if self.indexless || self.cost_index.is_empty() || self.units_cache.is_empty() {
            return self.sole_cost_currency_scan();
        }
        let mut counted = self.cost_index.cost_currencies();
        let answer = match (counted.next(), counted.next()) {
            (Some(only), None) => self
                .units_cache
                .values()
                .any(|stats| stats.counts.cost_positive > 0 || stats.counts.cost_negative > 0)
                .then(|| only.clone()),
            (None, _) => None,
            (Some(_), Some(_)) => return self.sole_cost_currency_scan(),
        };
        debug_assert_eq!(
            answer,
            self.sole_cost_currency_scan(),
            "the cost-currency counts disagree with a scan of positions; some \
             mutation path changed the cost index without counting it",
        );
        answer
    }

    /// The walk [`Self::sole_cost_currency`] replaced: its definition, and its
    /// fallback.
    fn sole_cost_currency_scan(&self) -> Option<crate::Currency> {
        let mut found: Option<&crate::Currency> = None;
        for position in self.positions.iter().filter(|p| !p.is_empty()) {
            let Some(cost) = &position.cost else { continue };
            match found {
                None => found = Some(&cost.currency),
                Some(c) if *c != cost.currency => return None,
                Some(_) => {}
            }
        }
        found.cloned()
    }

    /// Check if the given units would reduce (not augment) this inventory.
    ///
    /// Returns `true` if there's a position with the same currency but opposite
    /// sign, meaning these units would reduce the inventory rather than add to it.
    ///
    /// With [`ReductionScope::CostBearingOnly`], only positions **with** a cost
    /// basis are considered. Booking's gate,
    /// [`Self::is_booking_reduction`], considers every position, as beancount's
    /// `is_reduced_by` does.
    ///
    /// This is used to determine whether a posting is a sale/reduction or a
    /// purchase/augmentation.
    #[must_use]
    pub fn is_reduced_by(&self, units: &Amount, scope: ReductionScope) -> bool {
        // `units_cache` is `#[serde(skip)]` like `simple_index`. An empty
        // one over non-empty positions means it has not been built yet, and
        // reading it then would answer "not a reduction" for an inventory that
        // holds matching lots — booking the posting as an augmentation and
        // silently creating a duplicate lot. Fall back to the scan, as
        // `units()` does for the same gap.
        if self.units_cache.is_empty() && !self.positions.is_empty() {
            return self.is_reduced_by_scan(units, scope);
        }

        let answer = self.units_cache.get(&units.currency).is_some_and(|stats| {
            stats
                .counts
                .opposite(units.number.is_sign_positive(), scope)
                > 0
        });

        // The index is maintained incrementally by `add` and the reduction
        // commit paths; a missed update is a wrong answer, not a slow one.
        debug_assert_eq!(
            answer,
            self.is_reduced_by_scan(units, scope),
            "the cached sign counts disagree with a scan of positions — some \
             mutation path changed a lot without maintaining them",
        );
        answer
    }

    /// The scan [`Self::is_reduced_by`] replaced, kept as the definition the
    /// index is checked against and as the fallback for an unbuilt index.
    fn is_reduced_by_scan(&self, units: &Amount, scope: ReductionScope) -> bool {
        self.positions.iter().any(|pos| {
            pos.units.currency == units.currency
                && !pos.units.number.is_zero()
                && pos.units.number.is_sign_positive() != units.number.is_sign_positive()
                && match scope {
                    ReductionScope::AllPositions => true,
                    ReductionScope::CostBearingOnly => pos.cost.is_some(),
                }
        })
    }

    /// Whether a posting of `units` carrying `cost` would REDUCE this inventory
    /// under `method` — the single rule for the reduction-vs-augmentation
    /// decision. Booking (`BookingEngine::book`) asks it of each posting as
    /// written and records the answer on the booked posting
    /// ([`crate::Posting::booking`], #2390); `BookingEngine::apply`, the
    /// validator's inventory pass and the query's replay read that through
    /// [`crate::Posting::reduces`], and ask this only of a posting booking
    /// never decided, or of a filtered replay.
    ///
    /// A posting reduces only when it carries a cost spec (`cost.is_some()` —
    /// presence of the spec, which includes an empty/unresolved one like `{}`),
    /// the booking method isn't `NONE` (issue #1182 — `NONE` accumulates every
    /// posting as an augmentation, with no lot matching), and the inventory holds
    /// a position of the opposite sign in the same currency, held at cost or
    /// not ([`Self::is_reduced_by`] with [`ReductionScope::AllPositions`]), as
    /// beancount's `is_reduced_by` decides it. This gate was previously written
    /// byte-for-byte in both crates and the #1182 fix had to be applied twice.
    ///
    /// A position held without a cost counts: holding `10 BTC` bought without
    /// one, `-1 BTC {98.52 USD}` reduces, matches no lot, and fails (`No
    /// matching lot`, beancount's `No position matches`). It used to count only
    /// lots held at cost (#875), so that posting opened a short lot beside the
    /// uncosted long, and a purchase at cost after a sale without a cost spec
    /// (`-25 HOOG @ 1.60 EUR` leaving `-25 HOOG`) was an augmentation where
    /// bean-check 3.2.3 refuses it too.
    ///
    /// One exception, when the account holds lots of BOTH signs: a spec that
    /// matches none of the opposite-sign lots but does match a lot of the
    /// posting's own sign is an augmentation (#2384). Holding a short at 101
    /// and a long at 102, `+3 X {102 USD}` adds to the long side; it reduces
    /// nothing. Without the exception it was classed a reduction by the short
    /// and failed with `No matching lot`. A spec that matches no lot at all is
    /// still a reduction and still fails, which is what catches a mistyped
    /// cost, and it is what beancount does too.
    ///
    /// Deliberately not beancount's answer for the exceptional shape.
    /// Beancount's lot matching ignores sign, so it "reduces" the long lot by
    /// a positive amount: the units merge into it and take its acquisition
    /// date, backdating them. This books a new lot at the transaction date,
    /// with the same units and cost basis.
    ///
    /// Under `AVERAGE` the opposite side is one pool, and a sale's cost is a
    /// claim about the pool's average, not a lot filter
    /// ([`crate::average_claim_mismatch`], #2603). So there a spec also
    /// matches the opposite side when the pool accepts it as a claim, and the
    /// posting reduces (#2958). This is what keeps the answer the same for a
    /// booked posting: booking writes the pool's average into an `AVERAGE`
    /// sale's cost, and that average can equal the cost of a lot on the
    /// sale's own side. Holding a short at 101 beside longs at 100 and 102,
    /// `-1 X {}` reduces the longs and books as `-1 X {101 USD}`; read by
    /// lots, that booked posting matched the short and no long, and became a
    /// new short. Beancount has no `AVERAGE` booking, so there is no answer
    /// of its to follow.
    ///
    /// The `implicit_prices` plugin, which sees booked postings and no
    /// inventory, keeps its own copy of the `AVERAGE` half of this rule (a
    /// posting reduces when its account holds units at cost on the opposite
    /// side); a change to it here must reach that copy too.
    #[must_use]
    pub fn is_booking_reduction(
        &self,
        units: &Amount,
        cost: Option<&CostSpec>,
        method: BookingMethod,
    ) -> bool {
        let Some(spec) = cost else {
            return false;
        };
        if method == BookingMethod::None {
            return false;
        }
        // One cache lookup answers both questions: is there an opposite-sign
        // lot at all, and is there an own-sign one (without which the
        // exception cannot apply, so the common single-sided account never
        // scans). An unbuilt cache falls back to the scan definitions.
        let positive = units.number.is_sign_positive();
        // `own` stays lots held at cost: the exception below is about a spec
        // matching a LOT of the posting's own sign.
        let (opposite, own) = match self.units_cache.get(&units.currency) {
            Some(stats) => (
                stats
                    .counts
                    .opposite(positive, ReductionScope::AllPositions)
                    > 0,
                stats
                    .counts
                    .opposite(!positive, ReductionScope::CostBearingOnly)
                    > 0,
            ),
            None if !self.units_cache.is_empty() => (false, false),
            None => (
                self.is_reduced_by_scan(units, ReductionScope::AllPositions),
                true,
            ),
        };
        debug_assert_eq!(
            opposite,
            self.is_reduced_by_scan(units, ReductionScope::AllPositions),
            "the cached sign counts disagree with a scan of positions",
        );
        opposite && !(own && self.adds_to_its_own_side(units, spec, method))
    }

    /// Whether `spec` matches a lot of `units`' own sign and nothing on the
    /// opposite side: no lot there and, under `AVERAGE`, not the opposite
    /// pool either, which a cost names when the pool accepts it as a claim
    /// about its average ([`Self::average_pool_accepts`], #2958); see
    /// [`Self::is_booking_reduction`].
    ///
    /// O(lots) of the currency. The caller gates it on the account holding
    /// cost-bearing lots of both signs, the only case it can be `true`.
    fn adds_to_its_own_side(&self, units: &Amount, spec: &CostSpec, method: BookingMethod) -> bool {
        // `{*}` is an operation on the whole pool (#2068), never this shape.
        //
        // And only a spec that NAMES a per-unit cost: that cost is what says
        // "the own side". A spec of only a date or a label has nothing left to
        // compare once those are set aside below, so it would match every
        // own-side lot, and a mistyped lot date on a sale would silently open
        // a new position dated with the typo, where beancount (and this, for a
        // single-sided account) refuses it. `{}` never gets here usefully
        // either: it matches the opposite side.
        if spec.merge || spec.number.clone().and_then(|n| n.per_unit()).is_none() {
            return false;
        }
        let positive = units.number.is_sign_positive();
        // The two sides are matched differently, because a spec's date and
        // label mean different things on each. Against the OPPOSITE side the
        // spec is a reduction filter, date and label included. Against the
        // posting's own side it is an augmentation, where the date is the new
        // lot's acquisition date, not a filter, so only the cost is compared.
        // Booking fills that date in (`{102 USD}` books as `{102 USD,
        // <txn date>}`), and `apply` asks this again of the booked posting:
        // comparing the date would make the booked augmentation match nothing
        // and read as a failed reduction.
        let by_cost = CostSpec {
            date: None,
            label: None,
            ..spec.clone()
        };
        let mut own_side_match = false;
        for lot in self.positions.iter() {
            if lot.units.currency != units.currency
                || lot.cost.is_none()
                || lot.units.number.is_zero()
            {
                continue;
            }
            if lot.units.number.is_sign_positive() == positive {
                own_side_match = own_side_match || lot.matches_cost_spec(&by_cost);
            } else if lot.matches_cost_spec(spec) {
                return false;
            }
        }
        own_side_match
            && !(method == BookingMethod::Average && self.average_pool_accepts(units, spec))
    }

    /// Whether `spec`, on an `AVERAGE` sale of `units`, is a cost the pool it
    /// faces accepts as a claim about its average (#2958); see
    /// [`Self::is_booking_reduction`].
    ///
    /// The pool is the one `AVERAGE`'s reduction takes
    /// ([`Self::reduction_pool_exact`]), and the claim is held to it by
    /// [`crate::average_claim_mismatch`], the rule booking refuses a sale by,
    /// so a cost booking accepts on a sale is one this reads as naming the
    /// pool.
    ///
    /// Only a spec an `AVERAGE` sale can carry: no date or label, which the
    /// pool, one undated and unlabeled lot, does not have (#2627). A spec
    /// with one stays a lot filter, so a booked augmentation, whose date
    /// booking filled in, keeps its answer. And only a pool held in the
    /// spec's cost currency: the pool's lots in another currency are not
    /// what the spec names, and a pool mixing currencies has no average.
    fn average_pool_accepts(&self, units: &Amount, spec: &CostSpec) -> bool {
        let Some(number) = spec.number.clone() else {
            return false;
        };
        if spec.date.is_some() || spec.label.is_some() {
            return false;
        }
        let positive = units.number.is_sign_positive();
        let mut pool_currency: Option<&Currency> = spec.currency.as_ref();
        for lot in self.positions.iter() {
            let Some(cost) = lot.cost.as_ref() else {
                continue;
            };
            if lot.units.currency != units.currency
                || lot.units.number.is_zero()
                || lot.units.number.is_sign_positive() == positive
            {
                continue;
            }
            match pool_currency {
                Some(currency) if *currency != cost.currency => return false,
                Some(_) => {}
                None => pool_currency = Some(&cost.currency),
            }
        }
        self.reduction_pool_exact(units).is_some_and(|pool| {
            crate::average_claim_mismatch(number, units.number.clone(), &pool).is_none()
        })
    }

    /// Get the total book value (cost basis) for a currency.
    ///
    /// Returns the sum of all cost bases for positions of the given currency.
    pub fn book_value(&self, units_currency: &str) -> FxHashMap<crate::Currency, Number> {
        let mut totals: FxHashMap<crate::Currency, Number> = FxHashMap::default();

        for pos in self.positions.iter() {
            if pos.units.currency == units_currency
                && let Some(cost) = &pos.cost
            {
                *totals.entry(cost.currency.clone()).or_default() +=
                    &pos.units.number * &cost.number;
            }
        }

        totals
    }

    /// Add a position to the inventory.
    ///
    /// For positions without cost, this merges with existing positions
    /// of the same currency using O(1) `HashMap` lookup.
    ///
    /// For positions with cost, this adds as a new lot (O(1)).
    /// Lot aggregation for display purposes is handled separately at output time
    /// (e.g., in the query result formatter).
    ///
    /// # TLA+ Specification
    ///
    /// Implements `AddAmount` action from `Conservation.tla`:
    /// - Invariant: `inventory + totalReduced = totalAdded`
    /// - After add: `totalAdded' = totalAdded + amount`
    ///
    /// See: `spec/tla/Conservation.tla`
    pub fn add(&mut self, position: Position) {
        if position.is_empty() {
            return;
        }

        // An add moves only this currency's cache entry (and the cost index
        // and ordered index, which record for themselves).
        self.scratch_record_stats(&position.units.currency);

        // The currency's cache entry, looked up ONCE and held for the whole
        // add: the running total, the cost-less merge target and the counts
        // below all live in it. This was a `get` for the total, a second `get`
        // for the merge target and a `get_mut` to write them back, three
        // hashes of the same interned string per posting (an `add` runs for
        // every posting, twice: in booking and in the validator).
        let stats = self.units_cache.get_mut(&position.units.currency);

        let new_cached = stats.as_ref().map_or_else(
            || position.units.number.clone(),
            |s| &s.total + &position.units.number,
        );

        // Merge into an existing lot when this acquisition is indistinguishable
        // from one already held.
        //
        // Cost-less positions have always merged, through `simple_slot`. Lots
        // agreeing on commodity, cost per unit, cost currency, acquisition
        // date and label are indistinguishable in the same way: no attribute
        // the model records separates them, so keeping them apart only lets
        // the order they were WRITTEN decide which units a reduction consumes
        // (#2118). Merging makes the group one position, which is what it
        // already behaves as, and is what Python beancount stores.
        //
        // `cost_index` finds the target: it buckets by
        // `(units currency, cost number, cost currency)` in slot order, so
        // the first member agreeing on date and label is the one to join.
        // Buckets are a `SmallVec<[usize; 2]>`.
        let merge_idx = position.cost.as_ref().map_or_else(
            || stats.as_ref().and_then(|s| s.simple_slot),
            |cost| {
                if self.indexless {
                    // No index to consult: the same test, over every lot.
                    return self.positions.iter_slots().find_map(|(i, p)| {
                        (p.units.currency == position.units.currency
                            && p.cost.as_ref() == Some(cost))
                        .then_some(i)
                    });
                }
                let key = cost_key(&position)?;
                self.cost_index.get(&key)?.iter().copied().find(|&i| {
                    self.positions
                        .get(i)
                        .and_then(|p| p.cost.as_ref())
                        .is_some_and(|c| {
                            c.date == cost.date && c.label == cost.label && c.origin == cost.origin
                        })
                })
            },
        );
        if position.cost.is_none()
            && stats
                .as_ref()
                .is_some_and(|s| s.split && s.simple_slot.is_some())
        {
            self.merge_split_cash(&position.units);
            return;
        }
        let merged_units =
            merge_idx.map(|idx| &self.positions[idx].units.number + &position.units.number);

        // Bucket changes, worked out before touching the cache so the whole
        // update lands in ONE lookup below. A cost-less merge can flip the
        // lot's sign (adding -8 to a +3 lot), which moves it between buckets,
        // and a merge that nets to zero takes it out of them: a zero lot holds
        // nothing and is in no bucket (#2378).
        let vacated = merge_idx.map(|idx| {
            let lot = &self.positions[idx];
            (lot.cost.is_some(), lot.units.number.clone())
        });
        let occupied = (
            position.cost.is_some(),
            merged_units
                .clone()
                .unwrap_or(position.units.number.clone()),
        );

        // ONE mutable lookup for the total AND the counts. `add` runs once per
        // posting, and the units cache is keyed by an interned string whose
        // `Hash` walks its bytes — this used to be a `get` plus an `insert`,
        // and hanging the counts off a second map made it three hashes per
        // posting, which measured as a regression on ledgers that book no
        // cost specs. The entry looked up above, so only a currency's first
        // lot pays for a second hash and an owned key.
        let stats = if let Some(stats) = stats {
            stats.total = new_cached;
            if let Some((had_cost, had_units)) = vacated {
                stats.counts.bump(had_cost, had_units, -1);
            }
            stats.counts.bump(occupied.0, occupied.1, 1);
            Some(stats)
        } else {
            // No entry yet means no lot of this currency has ever been added,
            // so there is nothing to vacate: `merge_idx` came from
            // `simple_index`, which only names a lot that `add` already
            // counted.
            debug_assert!(
                vacated.is_none(),
                "merging into a lot whose currency has no cached entry",
            );
            let mut counts = SignCounts::default();
            counts.bump(occupied.0, occupied.1, 1);
            // A cost-less lot of a currency not yet held merges into nothing,
            // so it is pushed below, into the next slot, and becomes the
            // currency's merge target. Recorded here, in the one insert, rather
            // than by a second lookup after the push: this is the path of every
            // first posting of a currency to an account.
            let simple_slot = position.cost.is_none().then(|| self.positions.slot_count());
            self.units_cache.insert(
                position.units.currency.clone(),
                CurrencyStats {
                    total: new_cached,
                    split: false,
                    counts,
                    simple_slot,
                },
            );
            None
        };

        // For positions without cost, use index for O(1) lookup
        // Apply the merge, for a cost-bearing lot as much as a cost-less one.
        // The target already carries the same cost, date and label, so only
        // its units move: no index changes, because the slot is already in
        // `cost_index` and in the ordered index at the position the group
        // occupies. That is what keeps the group's place stable when part of
        // it drains.
        if let Some(idx) = merge_idx {
            debug_assert_eq!(
                self.positions[idx].cost.is_none(),
                position.cost.is_none(),
                "a merge target must match the incoming lot's cost-ness",
            );
            let merged = merged_units.expect("merged_units is Some whenever merge_idx is");
            // A lot netted to zero holds nothing; beancount drops it, and so
            // does this, or `report balances` lists `0 X {100 USD}` beside the
            // real holdings (#2378). The counts already left it out above.
            //
            // Cost-bearing lots only, on the `Owned` backing only. A cost-less
            // position has always stayed at zero and been hidden by consumers,
            // and dropping it would leave a tombstone every time a cash account
            // passes through zero. A `Shared` store is BQL's running `balance`,
            // where every full-lot sale nets a lot to zero: removing there
            // shifts every later slot and would need an O(lots) rebuild each
            // time, or a copy that undoes #1086.
            if merged.is_zero() && position.cost.is_some() && self.positions.is_owned() {
                self.cost_index_remove(idx);
                self.positions.remove(idx);
                return;
            }
            self.positions[idx].units.number = merged;
            return;
        }

        if position.cost.is_none() {
            // No existing position - add new one and index it
            // `push_slot`, not `len()`: with tombstones present the live
            // count is not the slot the lot lands in, and `simple_index`
            // stores slots.
            // The stats entry exists: the totals above were written before
            // this point for every currency that reaches here, into `stats`
            // when it was found, and by the `insert` when it was not, which
            // also named the slot this lands in.
            if let Some(stats) = stats {
                stats.simple_slot = Some(self.positions.push_slot(position));
            } else {
                let slot = self.positions.push_slot(position);
                debug_assert!(
                    self.units_cache
                        .values()
                        .any(|stats| stats.simple_slot == Some(slot)),
                    "the new currency's entry must name the slot its lot landed in",
                );
            }
            return;
        }

        // For positions with cost, just add as a new lot.
        // This is O(1) and keeps all lots separate, matching Python beancount behavior.
        // Lot aggregation for display purposes is handled separately in query output.
        let key = cost_key(&position);
        // Every position, not only cost-bearing ones: NONE's drain
        // (`LotScope::Any`) can take a cost-less lot, and an index that
        // omitted them picked a different lot than the scan.
        let ordering = position.units.currency.clone();
        let slot = self.positions.push_slot(position);
        if let Some(key) = key
            && !self.indexless
        {
            self.scratch_record_bucket(&key);
            self.cost_index.push(key, slot);
        }
        self.ordered_index_insert(&ordering, slot);
    }

    /// Some saved inventories have multiple cash positions for one currency.
    /// Merge them on the next addition without renumbering existing slots.
    #[cold]
    fn merge_split_cash(&mut self, amount: &Amount) {
        let mut slots = SmallVec::<[usize; 2]>::new();
        let mut sum = amount.number.clone();
        for (i, p) in self.positions.iter_slots() {
            if p.units.currency == amount.currency && p.cost.is_none() {
                slots.push(i);
                sum += p.units.number.clone();
            }
        }
        self.positions[slots[0]].units.number = sum;
        for &idx in &slots[1..] {
            self.positions[idx].units.number = Number::ZERO;
        }
        self.recompute_units_cache();
    }

    /// Add a position after validating its optional signed total cost.
    /// Exact unit costs already preserve the entire basis through splits and merges.
    ///
    /// # Errors
    /// Returns [`BookingError::InvalidLotTotal`] before modifying inventory if
    /// the supplied total has no corresponding cost or disagrees with it.
    pub fn add_with_total(
        &mut self,
        position: Position,
        total: Option<Number>,
    ) -> Result<(), BookingError> {
        if let Some(total) = total
            && position
                .cost
                .as_ref()
                .is_none_or(|cost| &position.units.number * &cost.number != total)
        {
            return Err(BookingError::InvalidLotTotal);
        }
        self.add(position);
        Ok(())
    }

    /// Drop `idx` from [`Self::cost_index`]. Called wherever a lot is
    /// tombstoned, since the slot stays valid but the lot is gone.
    pub(super) fn cost_index_remove(&mut self, idx: usize) {
        let Some(position) = self.positions.get(idx) else {
            return;
        };
        // Only pay for the ordered index when one has been built: this runs on
        // every drained lot, and cloning the currency to probe a map that is
        // not there is pure overhead for a ledger that never reduces with an
        // under-specified spec.
        let ordered = self
            .ordered_index
            .is_some()
            .then(|| position.units.currency.clone());
        if let Some(key) = cost_key(position) {
            self.scratch_record_bucket(&key);
            self.cost_index.remove_slot(&key, idx);
        }
        // The list is ordered, so find the entry rather than scanning for it:
        // a FIFO account drains its oldest lot over and over, and `retain`
        // walked every lot each time.
        let Some(currency) = ordered else {
            return;
        };
        // Out of `self` for the search, as in `ordered_index_insert`, so each
        // probe can read `self.positions`; put back below on every path.
        let Some(mut index) = self.ordered_index.take() else {
            return;
        };
        let order = index.order;
        let key = (self.order_key(order, idx), idx);
        if let Some(slots) = index.by_currency.get_mut(&currency) {
            // Found by binary search on the same (key, slot) order
            // `ordered_index_insert` placed it by: the lot is still live here
            // (callers remove it from the index before tombstoning it), and its
            // key reads only its cost, which no reduction changes. A linear
            // scan cost O(lots) for a lot away from the front, such as one a
            // sale names by its cost. Verified, with the scan as the fallback,
            // so a key that did move costs time, never correctness.
            let at = slots
                .partition_point(|&existing| (self.order_key(order, existing), existing) < key);
            let at = if slots.get(at) == Some(&idx) {
                Some(at)
            } else {
                slots.iter().position(|&existing| existing == idx)
            };
            if let Some(at) = at {
                slots.remove(at);
                // The position it held, so `end_scratch` puts it back there.
                // An emptied list is removed below and re-created by the undo.
                self.scratch_record(|_| ScratchUndo::OrderedRemoved {
                    currency: currency.clone(),
                    at,
                    slot: idx,
                });
            }
            if slots.is_empty() {
                index.by_currency.remove(&currency);
            }
        }
        self.ordered_index = Some(index);
    }

    /// Place `slot` under `currency`, keeping the list in (date, slot) order.
    ///
    /// Ledgers book in date order, so the new lot almost always belongs at the
    /// end and the search settles immediately; the binary search is what keeps
    /// an out-of-order lot correct rather than fast.
    fn ordered_index_insert(&mut self, currency: &crate::Currency, slot: usize) {
        // Maintain only an index that has been built. A ledger whose
        // reductions all resolve through `cost_index` never builds one and so
        // never pays for it: maintaining it from every `add` unconditionally
        // cost 6% on the `investment` shape, which never reads it.
        if !matches!(self.positions, PositionStore::Owned(_)) {
            return;
        }
        let Some(mut index) = self.ordered_index.take() else {
            return;
        };
        let order = index.order;
        let key = (self.order_key(order, slot), slot);
        // The index is OUT of `self` for the search, so the binary search can
        // read `self.positions` for each probe. Materializing the keys instead
        // — the obvious way around the borrow — makes every `add` walk the
        // whole currency, which is the quadratic this index exists to remove.
        // Asked only inside a scratch session: it is a second hash of the
        // currency on every add.
        let created = self.scratch.is_some() && !index.by_currency.contains_key(currency);
        let entry = index.by_currency.entry(currency.clone()).or_default();
        let at =
            entry.partition_point(|&existing| (self.order_key(order, existing), existing) < key);
        entry.insert(at, slot);
        self.scratch_record(|_| ScratchUndo::OrderedInserted {
            currency: currency.clone(),
            at,
            created,
        });
        self.ordered_index = Some(index);
    }

    /// The value `order` sorts `slot` by.
    ///
    /// Ties fall through to the slot number, which preserves source order.
    /// That tiebreak is ascending for EVERY ordering, including
    /// the descending ones: a descending method reverses its KEY here, and
    /// nothing reverses the walk, because reversing the walk reverses the
    /// tiebreak with it (#2115).
    fn order_key(&self, order: LotOrder, slot: usize) -> OrderKey<'_> {
        let cost = self.positions.get(slot).and_then(|p| p.cost.as_ref());
        let date = cost.and_then(|c| c.date);
        let execution = crate::ExecutionOrder::lot(cost.and_then(|c| c.origin.as_deref()));
        match order {
            LotOrder::Date => OrderKey::Date(date, execution),
            // Reversed KEY, never a reversed WALK. Reversing the walk reverses
            // the slot tiebreak along with it, which is how LIFO came to take
            // the LAST of two same-date lots while FIFO and HIFO take the
            // first (#2115). `Reverse` keeps the tiebreak ascending like its
            // siblings, and it sorts `None` LAST — exactly where the reversed
            // walk used to leave date-less lots, so only the tie moves.
            LotOrder::DateDescending => OrderKey::DateDescending(Reverse((date, execution))),
            // Negated rather than reversed, for the same reason.
            //
            // A cost-less lot counts as zero rather than as `None`. `None`
            // sorts BEFORE `Some`, which would put cost-less lots at the front
            // of a highest-cost-first walk — the opposite of where the
            // `map_or(Number::ZERO, ..)` this replaces put them. HIFO no
            // longer reaches one (a cost spec matches only lots held at cost,
            // #2396), so this only fixes where they sort.
            LotOrder::CostDescending => {
                OrderKey::CostDescending(-cost.map_or(Number::ZERO, |c| c.number.clone()))
            }
            LotOrder::Slot => OrderKey::Slot,
        }
    }

    pub(super) fn build_ordered_index(&mut self, order: LotOrder) {
        if !matches!(self.positions, PositionStore::Owned(_)) {
            return;
        }
        // Replaced wholesale below, so a scratch session keeps the old one.
        if self.scratch.is_some() {
            let prior = self.ordered_index.take();
            self.scratch_record(|_| ScratchUndo::OrderedIndex(prior));
        }
        let mut by_currency: FxHashMap<crate::Currency, VecDeque<usize>> = FxHashMap::default();
        for (idx, pos) in self.positions.iter_slots() {
            by_currency
                .entry(pos.units.currency.clone())
                .or_default()
                .push_back(idx);
        }
        for slots in by_currency.values_mut() {
            slots
                .make_contiguous()
                .sort_by_key(|&idx| (self.order_key(order, idx), idx));
        }
        self.ordered_index = Some(Box::new(OrderedIndex { order, by_currency }));
    }

    /// Every slot of `currency` in the index's order, as the deque's two
    /// halves (walk the first, then the second), or `None` when the index
    /// cannot answer and the caller must scan.
    ///
    /// Cost-less slots included — see the field's own note on why.
    fn ordered_candidates(
        &self,
        currency: &crate::Currency,
        order: LotOrder,
    ) -> Option<(&[usize], &[usize])> {
        let index = self.ordered_index.as_ref()?;
        // A different ordering answers a different question; scanning is the
        // only correct fallback until something rebuilds it.
        if index.order != order {
            return None;
        }
        Some(
            index
                .by_currency
                .get(currency)
                .map_or((&[][..], &[][..]), VecDeque::as_slices),
        )
    }

    /// Slots that could satisfy `spec` for `units`, or `None` when the spec
    /// names no per-unit cost and therefore every lot is a candidate.
    ///
    /// Returned ascending so callers see the same order a scan would.
    fn cost_candidates(&self, units: &Amount, spec: &CostSpec) -> Option<Vec<usize>> {
        // An `indexless` inventory has no index to answer from. An empty
        // index is complete (it holds no cost-bearing lot), so scanning finds
        // the same nothing; it scans anyway, as the harmless direction.
        // Answering from an index that is missing entries is NOT harmless:
        // the lot would never reach the predicate.
        if self.indexless || self.cost_index.is_empty() {
            return None;
        }
        let number = spec.number.clone().and_then(|n| n.per_unit())?;
        let currency = spec.currency.clone()?;
        let mut slots = self
            .cost_index
            .get(&(units.currency.clone(), number, currency))
            .cloned()
            .unwrap_or_default()
            .to_vec();
        slots.sort_unstable();
        Some(slots)
    }

    pub(super) fn sign_index_bump(&mut self, idx: usize, delta: i32) {
        // All three call sites pass an index they just read or wrote, so this
        // is defensive only. Returning rather than panicking keeps a future
        // caller's off-by-one out of the panic path; the counts then disagree
        // with a scan, which `is_reduced_by`'s assertion reports in debug.
        debug_assert!(
            idx < self.positions.slot_count(),
            "sign_index_bump called with out-of-range index {idx}",
        );
        let Some(position) = self.positions.get(idx) else {
            return;
        };
        // Read the two bits the bucket depends on and drop the borrow. Cloning
        // the `Position` here instead — which is what the obvious version does
        // to satisfy the borrow checker — costs an `Arc` bump per currency plus
        // the lot's label on EVERY add, and this runs on the hot path.
        let has_cost = position.cost.is_some();
        let units = position.units.number.clone();
        if let Some(stats) = self.units_cache.get_mut(&position.units.currency) {
            stats.counts.bump(has_cost, units, delta);
        }
        // No entry means no lots of this currency have been counted yet, which
        // only happens before `add` records the total. `add` inserts the entry
        // before calling this, and the rebuild path fills both together.
    }

    /// Reduce positions from the inventory using the specified booking method.
    ///
    /// # Arguments
    ///
    /// * `units` - The units to reduce (negative for selling)
    /// * `cost_spec` - Optional cost specification for matching lots
    /// * `method` - The booking method to use
    ///
    /// # Returns
    ///
    /// Returns a `BookingResult` with the matched positions and cost basis,
    /// or a `BookingError` if the reduction cannot be performed.
    ///
    /// # TLA+ Specification
    ///
    /// Implements `ReduceAmount` action from `Conservation.tla`:
    /// - Invariant: `inventory + totalReduced = totalAdded`
    /// - After reduce: `totalReduced' = totalReduced + amount`
    /// - Precondition: `amount <= inventory` (else `InsufficientUnits` error)
    ///
    /// Lot selection follows these TLA+ specs based on `method`:
    /// - `Fifo`: `FIFOCorrect.tla` - Oldest lots first (`selected_date <= all other dates`)
    /// - `Lifo`: `LIFOCorrect.tla` - Newest lots first (`selected_date >= all other dates`)
    /// - `Hifo`: `HIFOCorrect.tla` - Highest cost first (`selected_cost >= all other costs`)
    ///
    /// See: `spec/tla/Conservation.tla`, `spec/tla/FIFOCorrect.tla`, etc.
    pub fn reduce(
        &mut self,
        units: &Amount,
        cost_spec: Option<&CostSpec>,
        method: BookingMethod,
    ) -> Result<BookingResult, BookingError> {
        self.reduce_in(units, cost_spec, method, booking::Among::ALL)
    }

    /// [`Self::reduce`], drawing only from the lots `cost_spec` matches whose
    /// per-unit cost is one of `costs`.
    ///
    /// The lot selection of the experimental `use_total_cost_lot_matching`
    /// option (beancount#1055): `costs` comes from
    /// [`Self::stated_total_lot_costs`], and `cost_spec` names no number, so
    /// it filters on currency, date and label alone. The booking method then
    /// chooses among those lots exactly as it chooses among the lots any spec
    /// matches, which is what beancount does with its narrowed match list.
    /// AVERAGE, NONE and `{*}` select no lot by cost, so they ignore `costs`.
    ///
    /// # Errors
    ///
    /// As [`Self::reduce`].
    pub fn reduce_among(
        &mut self,
        units: &Amount,
        cost_spec: Option<&CostSpec>,
        method: BookingMethod,
        costs: &[Number],
    ) -> Result<BookingResult, BookingError> {
        self.reduce_in(units, cost_spec, method, booking::Among::costs(costs))
    }

    /// [`Self::reduce`] for a posting booking has already resolved: the
    /// realization every consumer of the booked ledger performs
    /// (`BookingEngine::apply` and its replays, the Late validator).
    ///
    /// Booking writes each reduction's cost from the lot it drew on, label
    /// included, so a booked cost without a label was booked from an
    /// unlabeled lot. As a spec, though, a missing label matches ANY label,
    /// and two lots that share cost and date and differ only by label both
    /// match it. STRICT and `STRICT_WITH_SIZE` used to refuse such a replay as
    /// ambiguous, even when booking had drained both lots under the
    /// total-match exception, so a ledger beancount accepts was rejected.
    /// Here, where those methods would report the ambiguity, the unlabeled
    /// lots the spec names are taken instead. Every reduction that books on
    /// its own books exactly as [`Self::reduce`] books it, and every other
    /// method is unchanged.
    ///
    /// Not for a spec the user wrote: beancount refuses `{100 USD,
    /// 2024-01-01}` beside a labelled and an unlabeled lot at that cost and
    /// date, and so does [`Self::reduce`].
    ///
    /// # Errors
    ///
    /// As [`Self::reduce`].
    pub fn reduce_booked(
        &mut self,
        units: &Amount,
        cost_spec: Option<&CostSpec>,
        method: BookingMethod,
    ) -> Result<BookingResult, BookingError> {
        self.reduce_in(units, cost_spec, method, booking::Among::BOOKED)
    }

    fn reduce_in(
        &mut self,
        units: &Amount,
        cost_spec: Option<&CostSpec>,
        method: BookingMethod,
        costs: booking::Among<'_>,
    ) -> Result<BookingResult, BookingError> {
        let spec = cost_spec.cloned().unwrap_or_default();

        // An AVERAGE sale takes from the account's pool, one undated,
        // unlabeled lot, so a date or label on its spec describes no lot and is
        // refused rather than dropped (#2627), as on a `{*}` sale (#2398,
        // where booking reports it in the merge's own words). Here rather than
        // in booking alone so every walk agrees: a sale written with its units
        // elided never reaches booking's lot matching, and is reduced first
        // by `apply`. A booked AVERAGE sale carries the pool's undated cost,
        // so replaying one never trips this.
        if method == BookingMethod::Average && !spec.merge {
            check_average_spec_date_or_label(&spec, units)?;
        }

        // Force a uniquely-owned positions Vector before any reduction mutates
        // it. `self.positions` MAY be structurally shared — BQL snapshots build
        // `Shared` stores via `Inventory::new_shared` — and every reduction
        // method below mutates it in place (via `IndexMut` / `retain`).
        //
        // The sharing comes from BQL, not from booking. Since #2056 the store
        // is a hybrid and `PositionStore::default()` is `Owned(Vec)`, so the
        // booking engine's inventories are owned and any copy of one is a
        // DEEP O(lots) copy rather than an imbl O(1) one. This comment
        // asserted the opposite until #2061, and that wrong claim is a good
        // part of why the copy went unexamined for so long — `Position::clone`
        // was growing 104x for 10x the input on the `investment` profiling
        // shape.
        //
        // `BookingEngine::book` no longer takes such a copy per transaction —
        // it previews through `try_reduce`, which computes from `&self` via
        // the `plan_*` halves in `booking.rs`, and copies only for an account
        // with more than one reducing posting in the same transaction.
        //
        // Mutating a SHARED imbl `Vector` in place drives
        // `imbl-sized-chunks`' copy-on-write into a use-after-free of the
        // interned `Arc<str>` inside `Position` — heap corruption / SIGSEGV on
        // large ledgers with many lot reductions (found by the rich-workload
        // profiler). Rebuilding from cloned positions restores a refcount-1
        // Vector with correct `Arc` refcounting, so in-place mutation below has
        // no shared chunk to corrupt.
        self.positions.make_owned();
        // In step with the store: the slots are unchanged, so the entries are
        // still right, and booking's lookups want the plain map.
        self.cost_index.make_owned();

        // Compaction does NOT run here. It renumbers slots, which would
        // invalidate an open undo log — and `apply` keeps one across the whole
        // transaction. `compact_if_sparse` is called by the engine after a
        // transaction commits, which is the only moment no slot index is held
        // and no rollback can still be required.
        // Compact here UNLESS a transaction is in flight. Compaction renumbers
        // slots and an open undo log refers to them, so `apply` defers it to
        // commit — but every other caller reduces without a log, and tying
        // compaction to `apply` alone would leave those inventories growing a
        // dead slot per closed lot forever.
        //
        // That is not hypothetical: the Late validator keeps its own
        // inventories across transactions and calls `reduce` directly, so it
        // would have accumulated one tombstone per sale for the life of the
        // ledger and scanned all of them on every reduction.
        //
        // No assertion about the tombstone ratio: a `{*}` merge legitimately
        // tombstones every matched lot and pushes one, so dead slots CAN
        // outnumber live ones mid-transaction.
        // A scratch session holds slot indices in its log just as an undo log
        // does (see `begin_scratch`).
        if !self.undo_open && self.scratch.is_none() {
            self.compact_if_sparse();
        }
        // A reduction moves only its own currency's cache entry; a method that
        // rebuilds every cache records them whole (`rebuild_index`).
        self.scratch_record_stats(&units.currency);

        // Ordered selection walks lots in date order, so give it the index
        // that holds them that way — built here, on the first reduction that
        // will actually read it, and maintained incrementally afterwards. A
        // STRICT account resolves through `cost_index` instead and never
        // reaches this, which is why the build is gated rather than
        // unconditional (#2083).
        // Which ordering this account's method consumes, if any. STRICT
        // resolves through `cost_index` instead and never reaches the walk, so
        // it builds nothing.
        let wanted_order = match method {
            BookingMethod::Fifo => Some(LotOrder::Date),
            BookingMethod::Lifo => Some(LotOrder::DateDescending),
            BookingMethod::Hifo => Some(LotOrder::CostDescending),
            _ => None,
        };
        if let Some(order) = wanted_order
            && self.ordered_index.as_ref().is_none_or(|i| i.order != order)
        {
            self.build_ordered_index(order);
        }

        // {*} merge operator: merge all lots into a single weighted-average-cost
        // lot before reducing, regardless of the account's booking method.
        if spec.merge {
            return self.reduce_merge(units);
        }

        match method {
            BookingMethod::Strict => self.reduce_strict(units, &spec, costs),
            BookingMethod::StrictWithSize => self.reduce_strict_with_size(units, &spec, costs),
            BookingMethod::Fifo => self.reduce_fifo(units, &spec, costs),
            BookingMethod::Lifo => self.reduce_lifo(units, &spec, costs),
            BookingMethod::Hifo => self.reduce_hifo(units, &spec, costs),
            BookingMethod::Average => self.reduce_average(units),
            BookingMethod::None => self.reduce_none(units),
        }
    }

    /// Remove all empty positions.
    pub fn compact(&mut self) {
        self.positions.retain(|p| !p.is_empty());
        self.rebuild_index();
    }

    /// Rebuild all caches (`simple_index` and `units_cache`) from positions.
    ///
    /// Called after operations that may invalidate them (`compact`'s retain) and
    /// on deserialization.
    fn rebuild_index(&mut self) {
        // Read before anything moves; see `ordered_was_built` below.
        let ordered_was_built = self.ordered_index.as_ref().map(|i| i.order);
        // Every cache is replaced below. Inside a scratch session the old ones
        // are kept whole, by move, for `end_scratch` to put back: a rebuilt
        // running total need not carry the scale the incremental one had.
        if self.scratch.is_some() {
            let units_cache = std::mem::take(&mut self.units_cache);
            let cost_index = std::mem::take(&mut self.cost_index);
            let ordered_index = self.ordered_index.take();
            self.scratch_record(|_| ScratchUndo::Whole {
                units_cache,
                cost_index,
                ordered_index,
            });
        }
        self.units_cache.clear();
        // A fresh map in the representation the store wants (#2388), rather
        // than clearing the old one: `modify_positions` and the deserializer
        // swap the store underneath it.
        self.cost_index = CostIndex::for_store(&self.positions);
        // Preserve whether the ordered index has been BUILT, rather than
        // building it here. A rebuild happens on compaction and on rollback,
        // neither of which means ordered selection is in use — repopulating
        // unconditionally handed the index (and its maintenance cost) to every
        // ledger, including the ones whose reductions all resolve through
        // `cost_index`.
        self.ordered_index = None;

        // The cost index is COMPLETE on both stores, because `add` finds its
        // merge target through it whichever store it is on. This used to skip
        // the shared store, to keep its per-row clone O(1); but `add` went on
        // indexing every lot added after the rebuild, so the map was partial
        // (lots from before it stopped merging) and still O(lots) to clone,
        // which is #2388. The shared store's map is persistent instead, so it
        // clones in O(1) and can be complete (see `CostIndex`).
        //
        // Only an `indexless` inventory has none, and it scans.
        let index_costs = !self.indexless;
        // The ordered index is for booking's ordered selection, which only the
        // owned store does: `reduce` converts a shared store first.
        let index_order = index_costs && self.positions.is_owned();

        for (idx, pos) in self.positions.iter_slots() {
            if index_costs && let Some(key) = cost_key(pos) {
                self.cost_index.push(key, idx);
            }
            if index_order && let Some(order) = ordered_was_built {
                self.ordered_index
                    .get_or_insert_with(|| {
                        Box::new(OrderedIndex {
                            order,
                            by_currency: FxHashMap::default(),
                        })
                    })
                    .by_currency
                    .entry(pos.units.currency.clone())
                    .or_default()
                    .push_back(idx);
            }
        }

        self.rebuild_units_cache();

        // The rebuilt ordered lists are in slot order; sort each into the
        // order its method consumes.
        self.sort_ordered_index(ordered_was_built);
    }

    /// Recompute `units_cache` from the positions: every currency's running
    /// total, sign counts and cost-less merge target, as
    /// [`Self::rebuild_index`] does as part of a full rebuild.
    ///
    /// On its own for `commit_average`, which keeps the cost index in step
    /// itself but must leave the totals as a rebuild leaves them: summed
    /// afresh over the lots now held, which can carry a narrower scale than a
    /// running total that once included a wider lot.
    fn rebuild_units_cache(&mut self) {
        self.units_cache.clear();
        for (idx, pos) in self.positions.iter_slots() {
            let slot = self
                .units_cache
                .entry(pos.units.currency.clone())
                .or_default();
            slot.counts
                .bump(pos.cost.is_some(), pos.units.number.clone(), 1);
            // Match incremental updates, including exact cancellation across representations.
            slot.total += &pos.units.number;

            if pos.cost.is_none() && (!pos.is_empty() || slot.simple_slot.is_none()) {
                slot.split |= slot
                    .simple_slot
                    .is_some_and(|i| !self.positions[i].is_empty());
                slot.simple_slot = Some(idx);
            }
        }
    }

    /// [`Self::rebuild_units_cache`] for an internal caller that keeps the
    /// cost index in step itself (`commit_average`). The drift guards check
    /// that it did (debug builds, and verify mode): the index must equal the
    /// one a full rebuild would make.
    pub(super) fn recompute_units_cache(&mut self) {
        if self.scratch.is_some() {
            let prior = std::mem::take(&mut self.units_cache);
            self.scratch_record(|_| ScratchUndo::UnitsCache(prior));
        }
        self.rebuild_units_cache();
        if crate::fast_paths::checking() {
            self.check_kept_cost_index();
        }
    }

    /// [`Self::recompute_units_cache`]'s drift guard: the cost index kept in
    /// step equals the one a full rebuild makes. Out of line, so the caller
    /// stays small.
    #[cold]
    #[inline(never)]
    fn check_kept_cost_index(&self) {
        let mut fresh = self.clone_for_witness();
        fresh.rebuild_index();
        let sorted = |inv: &Self| {
            let mut buckets: Vec<String> = match &inv.cost_index.map {
                CostMap::Owned(m) => m.iter().map(|(k, v)| format!("{k:?}={v:?}")).collect(),
                CostMap::Shared(m) => m.iter().map(|(k, v)| format!("{k:?}={v:?}")).collect(),
            };
            buckets.sort();
            let mut counts: Vec<String> = inv
                .cost_index
                .by_cost_currency
                .iter()
                .map(|c| format!("{c:?}"))
                .collect();
            counts.sort();
            (buckets, counts)
        };
        crate::verify_assert_eq!(
            crate::fast_paths::FastPath::Average,
            sorted(self),
            sorted(&fresh),
            "the cost index kept in step differs from a rebuilt one",
        );
    }

    /// The second half of a rebuilt ordered index (see
    /// [`Self::rebuild_index`]).
    fn sort_ordered_index(&mut self, ordered_was_built: Option<LotOrder>) {
        // The walk above pushed in slot order; ordered selection wants date
        // order with slot as the tiebreak. `sort_by_key` is stable, so the
        // slot order already there survives — the same two-level order
        // `plan_ordered` produced when it sorted per call.
        if let Some(order) = ordered_was_built {
            let keys: Vec<(crate::Currency, VecDeque<usize>)> = self
                .ordered_index
                .as_ref()
                .map(|i| {
                    i.by_currency
                        .iter()
                        .map(|(c, slots)| (c.clone(), slots.clone()))
                        .collect()
                })
                .unwrap_or_default();
            for (currency, mut slots) in keys {
                slots
                    .make_contiguous()
                    .sort_by_key(|&idx| (self.order_key(order, idx), idx));
                if let Some(index) = self.ordered_index.as_mut() {
                    index.by_currency.insert(currency, slots);
                }
            }
        }
    }

    /// Merge this inventory with another.
    pub fn merge(&mut self, other: &Self) {
        for pos in other.positions.iter() {
            self.add(pos.clone());
        }
    }

    /// Convert inventory to cost basis.
    ///
    /// Returns a new inventory where all positions are converted to their
    /// cost basis. Positions without cost are returned as-is.
    pub fn at_cost(&self) -> Self {
        let mut result = Self::new();

        for pos in self.positions.iter() {
            if pos.is_empty() {
                continue;
            }

            if let Some(cost) = &pos.cost {
                let total = &pos.units.number * &cost.number;
                result.add(Position::simple(Amount::new(total, &cost.currency)));
            } else {
                // No cost, keep as-is
                result.add(pos.clone());
            }
        }

        result
    }

    /// Convert inventory to units only.
    ///
    /// Returns a new inventory where all positions have their cost removed,
    /// effectively aggregating by currency only.
    pub fn at_units(&self) -> Self {
        let mut result = Self::new();

        for pos in self.positions.iter() {
            if pos.is_empty() {
                continue;
            }

            // Strip cost, keep only units
            result.add(Position::simple(pos.units.clone()));
        }

        result
    }
}

/// Sum the units of `currency` across `account` AND all of its sub-accounts,
/// over a map of per-account inventories.
///
/// Beancount's `balance Assets:Bank` assertion — and the pad math that targets
/// it — includes `Assets:Bank:Checking`, `Assets:Bank:Savings`, etc. (verified
/// against `bean-check`: an assertion on a parent passes when the balance is held
/// in a sub-account). Sub-account membership uses [`is_subaccount_or_equal`], so
/// the segment-boundary rule (`Assets:BankAlias` does NOT match `Assets:Bank`)
/// is shared.
///
/// The unindexed reference scan for that sum. No production code calls it:
/// the Late balance validator answers a `balance` assertion with
/// `rustledger-validate`'s `sum_account_subtree`, a range query through
/// [`for_each_strict_subaccount`], and this O(accounts) scan is the oracle
/// that function’s parity test compares it against.
pub fn sum_account_and_subaccounts<'a, I>(
    inventories: I,
    account: &str,
    currency: &Currency,
) -> Option<Number>
where
    I: IntoIterator<Item = (&'a Account, &'a Inventory)>,
{
    let total = inventories
        .into_iter()
        .filter(|(inv_account, _)| is_subaccount_or_equal(inv_account.as_str(), account))
        .map(|(_, inv)| inv.units(currency))
        .sum();
    Some(total)
}

/// Python's `str(Inventory)`, sorted by beancount's `Position.sortkey`.
///
/// For example `(55.00 USD, 10 AAPL {150.00 USD,
/// 2024-01-03})`, SORTED by beancount's `Position.sortkey`, not in the
/// balance's own order. The key is a currency rank (USD, EUR, JPY, CAD,
/// GBP, AUD, NZD, CHF first; any other currency `8 + len(code)`), then the
/// cost number, the cost currency and the units. The sort is stable, as
/// Python's is. So bean-query names `(-55.00 USD, 50.00 EUR)` while
/// listing the EUR posting first.
///
/// CANONICAL: shared by the `C` conversions narration and BQL's `str()`
/// (#2822), the "pad an entry with cost" message (#2901) and `sell_gains`, so
/// the renderings of one inventory cannot drift.
pub fn python_inventory_str<'a>(positions: impl IntoIterator<Item = &'a Position>) -> String {
    const CURRENCY_ORDER: [&str; 8] = ["USD", "EUR", "JPY", "CAD", "GBP", "AUD", "NZD", "CHF"];
    let rank = |currency: &str| {
        CURRENCY_ORDER
            .iter()
            .position(|c| *c == currency)
            .unwrap_or(CURRENCY_ORDER.len() + currency.len())
    };
    let mut sorted: Vec<&Position> = positions.into_iter().collect();
    sorted.sort_by(|a, b| {
        let key = |p: &Position| {
            (
                rank(p.units.currency.as_str()),
                p.cost
                    .as_ref()
                    .map_or(crate::Number::ZERO, |c| c.number.clone()),
                p.cost
                    .as_ref()
                    .map_or_else(String::new, |c| c.currency.to_string()),
                p.units.number.clone(),
            )
        };
        key(a).cmp(&key(b))
    });
    let positions: Vec<String> = sorted.into_iter().map(python_position_str).collect();
    format!("({})", positions.join(", "))
}

/// Python's `str(Position)`, as `10 AAPL {150.00 USD, 2024-01-03, "lot"}`.
///
/// The cost has no space inside its braces (the bean-query CELL renderer, and
/// [`Position`]'s `Display`, write `{ 150.00 USD}` instead).
pub fn python_position_str(p: &Position) -> String {
    match &p.cost {
        None => p.units.to_string(),
        Some(cost) => {
            let mut parts = vec![format!("{} {}", cost.number, cost.currency)];
            if let Some(date) = cost.date {
                parts.push(date.to_string());
            }
            if let Some(label) = &cost.label {
                parts.push(format!("\"{label}\""));
            }
            format!("{} {{{}}}", p.units, parts.join(", "))
        }
    }
}

/// Visit each strict sub-account of `account` that `index` holds, by a range
/// query rather than a scan.
///
/// `index` is a lexically sorted set of accounts (`Account`'s `Ord` and
/// `Borrow<str>` are lexical). The sub-accounts of `Assets:Bank` are exactly
/// the keys in the half-open range `["Assets:Bank:", "Assets:Bank;")` (`;` is
/// the byte after `:`), which captures every `Assets:Bank:*` and nothing else
/// (`Assets:Bank-Old` and `Assets:BankAlias` sort outside it), the
/// sub-account half of [`is_subaccount_or_equal`]. O(log A + subtree), where
/// [`sum_account_and_subaccounts`] scans every account: a subtree sum per
/// `balance` over a scan made a ledger with many padded balances quadratic.
///
/// The one implementation of that range query, used by the validator's
/// balance check (`sum_account_subtree`). The account
/// itself is the caller's to add. Generic over the key only so a test can
/// count how many keys a query reads; callers pass `BTreeSet<Account>`.
pub fn for_each_strict_subaccount<K>(
    index: &std::collections::BTreeSet<K>,
    account: &str,
    mut visit: impl FnMut(&K),
) where
    K: Ord + std::borrow::Borrow<str>,
{
    // The explicit `Bound` tuple gives `RangeBounds<str>` (a `&str..&str`
    // range would be `RangeBounds<&str>`, which `range::<str>` doesn't
    // accept). The two bound strings are built without `format!`: this runs
    // per balance assertion.
    let mut lower = String::with_capacity(account.len() + 1);
    lower.push_str(account);
    lower.push(':');
    let mut upper = String::with_capacity(account.len() + 1);
    upper.push_str(account);
    upper.push(';');
    let bounds = (
        std::ops::Bound::Included(lower.as_str()),
        std::ops::Bound::Excluded(upper.as_str()),
    );
    for sub in index.range::<str, _>(bounds) {
        visit(sub);
    }
}

impl fmt::Display for Inventory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return write!(f, "(empty)");
        }

        // Sort positions alphabetically by currency, then by cost for consistency
        let mut non_empty: Vec<_> = self.positions.iter().filter(|p| !p.is_empty()).collect();
        non_empty.sort_by(|a, b| {
            // First by currency
            let cmp = a.units.currency.cmp(&b.units.currency);
            if cmp != std::cmp::Ordering::Equal {
                return cmp;
            }
            // Then by cost (if present)
            match (&a.cost, &b.cost) {
                (Some(ca), Some(cb)) => ca.number.cmp(&cb.number),
                (Some(_), None) => std::cmp::Ordering::Greater,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (None, None) => std::cmp::Ordering::Equal,
            }
        });

        for (i, pos) in non_empty.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{pos}")?;
        }
        Ok(())
    }
}

impl Inventory {
    /// Build an inventory from positions.
    pub fn from_positions<I>(iter: I) -> Self
    where
        I: IntoIterator<Item = Position>,
    {
        let mut inv = Self::new();
        for pos in iter {
            inv.add(pos);
        }
        inv
    }
}

#[cfg(test)]
mod tests {

    /// `new_shared` must actually produce the shared backing, and a serde
    /// round-trip must land back in `Owned`.
    ///
    /// Both are load-bearing and neither is visible from the public API: the
    /// backing is a private enum, so nothing outside this module can observe
    /// which one an inventory holds. Without this test, `new_shared` could
    /// quietly return the contiguous backing and the only symptom would be
    /// BQL's JOURNAL memory going from 31 MB back to 395 MB on a large
    /// ledger — a regression no unit test would catch. Copilot's catch on
    /// #2056.
    #[test]
    fn new_shared_is_shared_and_a_round_trip_is_owned() {
        let mut shared = Inventory::new_shared();
        assert!(
            matches!(shared.positions, PositionStore::Shared(_)),
            "new_shared must use the structurally-shared backing",
        );

        // Adding must not silently convert it — the per-row snapshot in BQL
        // adds to this inventory between every clone.
        shared.add(Position::simple(Amount::new(dec!(5), "USD")));
        assert!(
            matches!(shared.positions, PositionStore::Shared(_)),
            "add must keep the shared backing; converting here would restore \
             the O(rows x lots) blow-up #1086 is about",
        );

        // ...but a reduction does convert, deliberately: it mutates heavily
        // and wants contiguous storage.
        let mut reduced = Inventory::new_shared();
        reduced.add(Position::simple(Amount::new(dec!(5), "USD")));
        let _ = reduced.reduce(&Amount::new(dec!(-2), "USD"), None, BookingMethod::None);
        assert!(
            matches!(reduced.positions, PositionStore::Owned(_)),
            "reduce must switch to the contiguous backing",
        );

        // The default constructor is contiguous.
        assert!(matches!(
            Inventory::new().positions,
            PositionStore::Owned(_)
        ));

        // Serde carries a plain sequence and lands in `Owned`.
        let json = serde_json::to_string(&shared).expect("serializes");
        let back: Inventory = serde_json::from_str(&json).expect("deserializes");
        assert!(
            matches!(back.positions, PositionStore::Owned(_)),
            "a round-trip lands in the contiguous backing",
        );
        assert_eq!(back.units("USD"), dec!(5), "and preserves the positions");
    }

    /// A snapshot of a shared inventory keeps its lots when the original is
    /// added to afterwards, and the lots the add does not touch stay one
    /// allocation between the two: the copy-on-write copies the lot it
    /// writes, not every lot of the node (the BQL running balance).
    #[test]
    fn test_shared_add_after_a_snapshot_copies_only_the_lot_it_writes() {
        let lot = |n: i64, cost: i64| {
            Position::with_cost(
                Amount::new(Number::from(n), "X"),
                Cost::new(Number::from(cost), "USD"),
            )
        };
        let mut running = Inventory::new_shared();
        running.add(lot(1, 10));
        running.add(lot(1, 20));
        running.add(Position::simple(Amount::new(dec!(5), "USD")));
        let snapshot = running.clone();

        // Merges into the 10 USD lot and the USD position, in place.
        running.add(lot(2, 10));
        running.add(Position::simple(Amount::new(dec!(1), "USD")));

        let shown = |inv: &Inventory| -> Vec<String> {
            inv.positions.iter().map(ToString::to_string).collect()
        };
        assert_eq!(shown(&snapshot).len(), 3);
        assert_eq!(snapshot.units("X"), dec!(2));
        assert_eq!(snapshot.units("USD"), dec!(5));
        assert_eq!(running.units("X"), dec!(4));
        assert_eq!(running.units("USD"), dec!(6));
        assert_eq!(
            shown(&running)[1],
            shown(&snapshot)[1],
            "the 20 USD lot is unchanged"
        );

        let (PositionStore::Shared(before), PositionStore::Shared(after)) =
            (&snapshot.positions, &running.positions)
        else {
            panic!("both keep the shared backing");
        };
        assert!(
            !Arc::ptr_eq(&before[0], &after[0]),
            "the written lot is copied"
        );
        assert!(
            Arc::ptr_eq(&before[1], &after[1]),
            "an untouched lot is shared"
        );
        assert!(
            !Arc::ptr_eq(&before[2], &after[2]),
            "the written position is copied"
        );
    }

    #[test]
    fn deserialized_inventory_accepts_wide_totals() {
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(Number::MAX, "USD")));

        let mut round_tripped: Inventory =
            serde_json::from_str(&serde_json::to_string(&inv).expect("serialize"))
                .expect("deserialize");

        assert!(
            !round_tripped.positions.is_empty(),
            "the positions survive the round-trip"
        );
        assert!(
            !round_tripped.units_cache.is_empty(),
            "and so do the caches now — deserialization rebuilds them"
        );

        round_tripped.add(Position::simple(Amount::new(Number::ONE, "USD")));
        assert_eq!(round_tripped.units("USD"), Number::MAX + Number::ONE);
        assert_eq!(round_tripped.positions().count(), 1);
    }

    /// Keep legacy cash positions on load and combine them on the next deposit.
    #[test]
    fn split_cash_positions_recombine_on_deposit() {
        let json = r#"{"positions":[
            {"units":{"number":"100","currency":"USD"},"cost":null},
            {"units":{"number":"5","currency":"USD"},"cost":null}]}"#;
        let mut inv: Inventory = serde_json::from_str(json).unwrap();
        assert_eq!(inv.units("USD"), dec!(105), "the total sums every lot");
        assert_eq!(
            inv.positions().count(),
            2,
            "the lots are preserved as given"
        );
        let third = Number::ONE / dec!(3);
        inv.add(Position::simple(Amount::new(third.clone(), "USD")));
        assert_eq!(inv.units("USD"), dec!(105) + third);
        assert_eq!(inv.positions().filter(|p| !p.is_empty()).count(), 1);
    }

    #[test]
    fn small_units_survive_cancellation_snapshots_and_undo() {
        let cash = |n| Position::simple(Amount::new(n, "EUR"));
        for mut inv in [Inventory::new(), Inventory::new_shared()] {
            let tiny = Number::new(1, 28);
            let big = dec!(1000);
            inv.add(cash(big.clone()));
            inv.add(cash(tiny.clone()));
            let expected = big.clone() + tiny.clone();
            assert_eq!(inv.units("EUR"), expected);
            let mut restored: Inventory =
                serde_json::from_str(&serde_json::to_string(&inv).unwrap()).unwrap();
            restored.begin_undo();
            restored.add(cash(-big.clone()));
            assert_eq!(restored.units("EUR"), tiny);
            restored.rollback_undo();
            assert_eq!(restored.units("EUR"), expected);
            let before = inv.detached_snapshot();
            for _ in 0..3 {
                inv.add(cash(-big.clone()));
                assert_eq!(inv.units("EUR"), tiny);
                inv.add(cash(big.clone()));
                assert_eq!(inv.units("EUR"), expected);
                assert_eq!(inv.positions().count(), 1);
            }
            inv.add(cash(-tiny));
            assert_eq!(inv.units("EUR"), big);
            assert_eq!(before.units("EUR"), expected);
        }
    }

    #[test]
    fn inventory_rejects_invalid_amounts_before_cache_reconstruction() {
        for invalid in ["bad", "1/0", "(1 / 0)", ""] {
            let input = serde_json::json!({"positions": [
                {"units":{"number":"7","currency":"EUR"},"cost":null},
                {"units":{"number":invalid,"currency":"EUR"},"cost":null}
            ]});
            assert!(
                serde_json::from_value::<Inventory>(input).is_err(),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn restored_inventory_keeps_a_third_after_wide_cancellation() {
        let wide = Number::MAX * Number::MAX;
        let third = Number::ONE / dec!(3);
        let mut inv = Inventory::new();
        for (price, amount) in [(1, wide.clone()), (2, third.clone()), (3, -wide)] {
            inv.add(Position::with_cost(
                Amount::new(amount, "ABC"),
                Cost::new(Number::from(price), "EUR"),
            ));
        }
        let mut restored: Inventory =
            serde_json::from_str(&serde_json::to_string(&inv).unwrap()).unwrap();
        assert_eq!(restored.units("ABC"), third);
        assert_eq!(restored.positions().count(), 3);
        restored.add(Position::with_cost(
            Amount::new(-third, "ABC"),
            Cost::new(dec!(2), "EUR"),
        ));
        assert_eq!(restored.positions().count(), 2);
        assert!(restored.units("ABC").is_zero());
    }

    #[test]
    fn a_wide_inventory_total_deserializes_exactly() {
        let max = Number::MAX.to_string();
        let json = format!(
            r#"{{"positions":[
                {{"units":{{"number":"{max}","currency":"USD"}},
                  "cost":{{"number":"1","currency":"EUR","date":null,"label":null}}}},
                {{"units":{{"number":"{max}","currency":"USD"}},"cost":null}}]}}"#
        );
        let restored = serde_json::from_str::<Inventory>(&json).unwrap();
        assert_eq!(restored.units("USD"), Number::MAX * 2);
    }

    /// `positions` stays REQUIRED.
    ///
    /// The derive this replaced made it so, and routing deserialization through
    /// a wire struct is exactly the kind of change that silently relaxes it —
    /// a stray `#[serde(default)]` turns a malformed document into an empty
    /// inventory. It did, in the first draft of this change.
    #[test]
    fn a_payload_without_positions_is_rejected() {
        let err = serde_json::from_str::<Inventory>("{}")
            .expect_err("an inventory without positions is malformed");
        assert!(
            err.to_string().contains("missing field"),
            "expected a missing-field error, got: {err}",
        );
    }

    /// Mutating a deserialized inventory must not corrupt it.
    ///
    /// This is the case the rebuild exists for. `add` trusts both caches: it
    /// reads `units_cache.get(..).unwrap_or_default()` as the running total and
    /// `simple_index` as the lot to merge into. With both empty it read 0 for an
    /// inventory already holding 100 USD, wrote that back as the new total, and
    /// appended a second cost-less USD lot instead of merging — so a round-tripped
    /// 100 USD inventory answered `units("USD") == 5` after adding 5, holding two
    /// lots where the type's own invariant allows one.
    #[test]
    fn adding_to_a_deserialized_inventory_keeps_the_running_total() {
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(dec!(100), "USD")));

        let mut round_tripped: Inventory =
            serde_json::from_str(&serde_json::to_string(&inv).expect("serialize"))
                .expect("deserialize");
        assert_eq!(
            round_tripped.units("USD"),
            dec!(100),
            "the round-trip preserves the total"
        );

        round_tripped.add(Position::simple(Amount::new(dec!(5), "USD")));

        assert_eq!(
            round_tripped.units("USD"),
            dec!(105),
            "add must extend the existing total, not replace it"
        );
        assert_eq!(
            round_tripped.positions().count(),
            1,
            "a cost-less add merges into the existing lot rather than appending"
        );
    }

    #[test]
    fn wide_merge_preserves_opposite_lot() {
        let mut inv = Inventory::new();
        // Different costs, so these are two lots and not one.
        inv.add(Position::with_cost(
            Amount::new(Number::MAX, "CORP"),
            Cost::new(Number::new(1, 2), "USD"),
        ));
        inv.add(Position::with_cost(
            Amount::new(-Number::MAX, "CORP"),
            Cost::new(Number::new(2, 2), "USD"),
        ));

        assert!(inv.units("CORP").is_zero());
        inv.add(Position::with_cost(
            Amount::new(Number::ONE, "CORP"),
            Cost::new(Number::new(1, 2), "USD"),
        ));
        assert_eq!(inv.units("CORP"), Number::ONE);
        assert!(inv.positions().any(|p| p.units.number == -Number::MAX));
        assert!(
            inv.positions()
                .any(|p| p.units.number == Number::MAX + Number::ONE)
        );
    }

    // #2365: the undo log is how a failed transaction is reverted without
    // copying the inventory, and until these tests nothing in this crate
    // exercised it. Its only coverage lived in `rustledger-booking`, which
    // `cargo mutants --package rustledger-core` never runs.

    fn corp_lot(units: i64, cost_cents: i64) -> Position {
        Position::with_cost(
            Amount::new(Number::new(units, 0), "CORP"),
            Cost::new(Number::new(cost_cents, 2), "USD"),
        )
    }

    /// Rolling back restores the inventory exactly, for every kind of change a
    /// transaction can make: a lot modified in place, a lot removed outright,
    /// and a lot appended.
    ///
    /// The removal matters separately. Restoring a lot whose slot was
    /// tombstoned has to increment the live count; getting that wrong leaves
    /// the positions looking right while `len()` does not, so `len()` is
    /// checked on its own.
    #[test]
    fn rollback_undo_restores_every_kind_of_change() {
        let mut inv = Inventory::new();
        inv.add(corp_lot(10, 1));
        inv.add(corp_lot(20, 2));
        let before: Vec<Position> = inv.positions().cloned().collect();
        let len_before = inv.len();
        assert!(!inv.undo_is_open());

        inv.begin_undo();
        assert!(inv.undo_is_open(), "begin_undo opens the log");
        // FIFO: -15 removes the first lot entirely and takes 5 from the second.
        inv.reduce(
            &Amount::new(Number::new(-15, 0), "CORP"),
            None,
            BookingMethod::Fifo,
        )
        .expect("reduces");
        inv.add(corp_lot(7, 3));
        assert_ne!(
            inv.positions().cloned().collect::<Vec<_>>(),
            before,
            "the transaction really changed the inventory"
        );

        inv.rollback_undo();

        assert!(!inv.undo_is_open(), "rollback closes the log");
        let after: Vec<Position> = inv.positions().cloned().collect();
        assert_eq!(after, before, "every lot is back as it was");
        assert_eq!(inv.len(), len_before, "the live count is restored too");
        assert_eq!(
            inv.units("CORP"),
            Number::new(30, 0),
            "and the derived caches are rebuilt"
        );
    }

    /// Committing keeps the transaction's changes and closes the log, so the
    /// next log starts from the committed state rather than the original one.
    #[test]
    fn commit_undo_keeps_the_changes_and_closes_the_log() {
        let mut inv = Inventory::new();
        inv.add(corp_lot(10, 1));

        inv.begin_undo();
        inv.add(corp_lot(5, 2));
        inv.commit_undo();

        assert!(!inv.undo_is_open(), "commit closes the log");
        assert_eq!(inv.units("CORP"), Number::new(15, 0));

        inv.begin_undo();
        inv.add(corp_lot(1, 3));
        inv.rollback_undo();
        assert_eq!(
            inv.units("CORP"),
            Number::new(15, 0),
            "a later rollback returns to the committed state, not the original"
        );
    }

    #[test]
    fn same_sign_lots_total_exactly() {
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(Number::new(10, 0), "CORP"),
            Cost::new(Number::new(1, 2), "USD"),
        ));
        inv.add(Position::with_cost(
            Amount::new(Number::new(20, 0), "CORP"),
            Cost::new(Number::new(2, 2), "USD"),
        ));

        assert_eq!(inv.units("CORP"), dec!(30));
    }

    #[test]
    fn short_lots_total_exactly() {
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(Number::new(-10, 0), "CORP"),
            Cost::new(Number::new(1, 2), "USD"),
        ));
        inv.add(Position::with_cost(
            Amount::new(Number::new(-20, 0), "CORP"),
            Cost::new(Number::new(2, 2), "USD"),
        ));

        assert_eq!(inv.units("CORP"), dec!(-30));
    }

    #[test]
    fn missing_cache_still_returns_exact_total() {
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(Number::new(10, 0), "CORP"),
            Cost::new(Number::new(1, 2), "USD"),
        ));
        inv.units_cache.clear();
        assert!(
            !inv.positions.is_empty(),
            "the positions must survive the wipe"
        );

        assert_eq!(inv.units("CORP"), dec!(10));
    }

    /// `is_reduced_by` falls back to the scan when its caches are missing.
    ///
    /// The same missing-caches state as the test above, and the same reason it
    /// needs building by hand: the public API no longer reaches it. Here the
    /// cost of skipping the guard is the one its comment names: an empty cache
    /// reads as "not a reduction" for an inventory holding a matching lot, so a
    /// sale books as an augmentation and silently creates a duplicate lot.
    ///
    /// Unlike its sibling, this guard's surviving mutant (`&&` -> `||`) is
    /// equivalent: it only sends more calls down the scan, which is the ground
    /// truth. What this pins is the guard itself (#2365).
    #[test]
    fn is_reduced_by_scans_when_its_caches_are_missing() {
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(Number::new(10, 0), "CORP"),
            Cost::new(Number::new(1, 2), "USD"),
        ));
        inv.units_cache.clear();
        assert!(
            !inv.positions.is_empty(),
            "the positions must survive the wipe"
        );

        assert!(
            inv.is_reduced_by(
                &Amount::new(Number::new(-5, 0), "CORP"),
                ReductionScope::CostBearingOnly
            ),
            "a sale against a held lot is a reduction, caches or not"
        );
    }

    use super::*;
    use crate::Cost;
    use crate::NaiveDate;
    use rustledger_core::dec;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        crate::naive_date(year, month, day).unwrap()
    }

    #[test]
    fn test_empty_inventory() {
        let inv = Inventory::new();
        assert!(inv.is_empty());
        assert_eq!(inv.len(), 0);
    }

    #[test]
    fn test_add_simple() {
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(dec!(100), "USD")));

        assert!(!inv.is_empty());
        assert_eq!(inv.units("USD"), dec!(100));
    }

    #[test]
    fn test_add_merge_simple() {
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(dec!(100), "USD")));
        inv.add(Position::simple(Amount::new(dec!(50), "USD")));

        // Should merge into one position
        assert_eq!(inv.len(), 1);
        assert_eq!(inv.units("USD"), dec!(150));
    }

    #[test]
    fn test_add_with_cost_no_merge() {
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(160.00), "USD").with_date(date(2024, 1, 15));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost2));

        // Should NOT merge - different costs
        assert_eq!(inv.len(), 2);
        assert_eq!(inv.units("AAPL"), dec!(15));
    }

    #[test]
    fn test_currencies() {
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(dec!(100), "USD")));
        inv.add(Position::simple(Amount::new(dec!(50), "EUR")));
        inv.add(Position::simple(Amount::new(dec!(10), "AAPL")));

        let currencies = inv.currencies();
        assert_eq!(currencies.len(), 3);
        assert!(currencies.contains(&"USD"));
        assert!(currencies.contains(&"EUR"));
        assert!(currencies.contains(&"AAPL"));
    }

    #[test]
    fn test_reduce_strict_unique() {
        let mut inv = Inventory::new();
        let cost = Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost));

        let result = inv
            .reduce(&Amount::new(dec!(-5), "AAPL"), None, BookingMethod::Strict)
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(5));
        assert!(result.cost_basis.is_some());
        assert_eq!(result.cost_basis.unwrap().number, dec!(750.00)); // 5 * 150
    }

    #[test]
    fn test_reduce_strict_multiple_match_with_different_costs_is_ambiguous() {
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(160.00), "USD").with_date(date(2024, 1, 15));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost2));

        // Per Python beancount: a wildcard reduction (`-3 AAPL` with no cost
        // spec) against an inventory with lots at different costs is
        // genuinely ambiguous and must error. Issue #737.
        let result = inv.reduce(&Amount::new(dec!(-3), "AAPL"), None, BookingMethod::Strict);

        assert!(
            matches!(result, Err(BookingError::AmbiguousMatch { .. })),
            "expected AmbiguousMatch, got {result:?}"
        );
        // Inventory unchanged after a failed reduction
        assert_eq!(inv.units("AAPL"), dec!(15));
    }

    #[test]
    fn test_reduce_strict_multiple_match_with_identical_costs_uses_fifo() {
        let mut inv = Inventory::new();

        // Two lots with identical cost — interchangeable, so FIFO is fine.
        let cost = Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 1));

        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            cost.clone(),
        ));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost));

        let result = inv
            .reduce(&Amount::new(dec!(-3), "AAPL"), None, BookingMethod::Strict)
            .expect("identical lots should fall back to FIFO without error");

        assert_eq!(inv.units("AAPL"), dec!(12));
        assert_eq!(result.cost_basis.unwrap().number, dec!(450.00));
    }

    #[test]
    fn test_reduce_strict_same_cost_different_dates_is_ambiguous() {
        // #2097. Two lots at the same cost number, differing only in
        // acquisition date. This used to drain them FIFO on the grounds that
        // the lots were interchangeable. They are not: whichever survives
        // carries its own date, and holding period drives the short/long
        // split in `report capgains` and per-lot IRR eligibility. Beancount
        // rejects it too — `booking_method_STRICT` has no fallback.
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 15));
        let cost2 = Cost::new(dec!(150.00), "USD").with_date(date(2024, 2, 15));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost2));

        let err = inv
            .reduce(&Amount::new(dec!(-5), "AAPL"), None, BookingMethod::Strict)
            .expect_err("a partial sale cannot choose between two dated lots");
        assert!(
            matches!(err, BookingError::AmbiguousMatch { num_matches: 2, .. }),
            "expected AmbiguousMatch over the two dated lots, got {err:?}"
        );

        // And it left the inventory alone.
        assert_eq!(inv.units("AAPL"), dec!(20));
    }

    /// 45 X unlabeled and 36 X labelled "lot79", at the same cost and date:
    /// the lots of #3267.
    fn lots_differing_only_by_label() -> (Inventory, Cost) {
        let cost = Cost::new(dec!(194.0308), "EUR").with_date(date(2020, 9, 7));
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(dec!(45), "X"),
            cost.clone(),
        ));
        inv.add(Position::with_cost(
            Amount::new(dec!(36), "X"),
            cost.clone().with_label("lot79"),
        ));
        (inv, cost)
    }

    /// The spec booking writes for a reduction of the lot at `cost`.
    fn booked_spec(cost: &Cost) -> CostSpec {
        CostSpec::empty()
            .with_number(crate::CostNumber::PerUnit {
                value: cost.number.clone(),
            })
            .with_currency(cost.currency.clone())
            .with_date(cost.date.expect("dated"))
    }

    #[test]
    fn test_reduce_booked_strict_unlabeled_spec_names_the_unlabeled_lot() {
        // #3267: booking sells the total of both lots and writes one posting
        // per lot. Replaying the unlabeled lot's posting must take that lot,
        // not refuse it because a missing label also matches "lot79".
        for method in [BookingMethod::Strict, BookingMethod::StrictWithSize] {
            let (mut inv, cost) = lots_differing_only_by_label();
            let sold = inv
                .clone()
                .reduce(
                    &Amount::new(dec!(-81), "X"),
                    Some(&CostSpec::empty()),
                    method,
                )
                .expect("the total of the matching lots books");
            assert_eq!(sold.matched.len(), 2, "{method:?}");

            let spec = booked_spec(&cost);
            inv.reduce_booked(&Amount::new(dec!(-45), "X"), Some(&spec), method)
                .expect("the booked posting names the unlabeled lot");
            let left: Vec<_> = inv.positions().filter(|p| !p.is_empty()).collect();
            assert_eq!(left.len(), 1, "{method:?}: {left:?}");
            assert_eq!(left[0].units.number, dec!(36));
            assert_eq!(
                left[0].cost.as_ref().and_then(|c| c.label.as_deref()),
                Some("lot79")
            );
            let label = CostSpec {
                label: Some("lot79".into()),
                ..spec
            };
            inv.reduce_booked(&Amount::new(dec!(-36), "X"), Some(&label), method)
                .expect("then the labelled lot's posting");
            assert!(inv.is_empty(), "{method:?}: {inv:?}");
        }
    }

    #[test]
    fn test_reduce_strict_written_unlabeled_spec_stays_ambiguous() {
        // The same spec WRITTEN by the user matches every label, as
        // beancount's does: bean-check 3.2.3 refuses this sale too.
        let (mut inv, cost) = lots_differing_only_by_label();
        let err = inv
            .reduce(
                &Amount::new(dec!(-45), "X"),
                Some(&booked_spec(&cost)),
                BookingMethod::Strict,
            )
            .expect_err("a written spec without a label matches both lots");
        assert!(
            matches!(err, BookingError::AmbiguousMatch { num_matches: 2, .. }),
            "{err:?}"
        );
        assert_eq!(inv.units("X"), dec!(81));
    }

    #[test]
    fn test_reduce_booked_strict_books_as_written_when_it_books() {
        // Narrowing is the fallback for a refusal only: a booked spec that
        // books on its own, here as the total of both lots, books exactly as
        // `reduce` books it rather than being cut down to the unlabeled lot.
        let (mut inv, cost) = lots_differing_only_by_label();
        let result = inv
            .reduce_booked(
                &Amount::new(dec!(-81), "X"),
                Some(&booked_spec(&cost)),
                BookingMethod::Strict,
            )
            .expect("the total books");
        assert_eq!(result.matched.len(), 2);
        assert!(inv.is_empty());

        // And a partial take of the unlabeled lot leaves the labelled one.
        let (mut inv, cost) = lots_differing_only_by_label();
        inv.reduce_booked(
            &Amount::new(dec!(-5), "X"),
            Some(&booked_spec(&cost)),
            BookingMethod::Strict,
        )
        .expect("a partial take of the unlabeled lot");
        let mut left: Vec<_> = inv
            .positions()
            .map(|p| {
                (
                    p.units.number.clone(),
                    p.cost.as_ref().and_then(|c| c.label.clone()),
                )
            })
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec![(dec!(36), Some("lot79".into())), (dec!(40), None)]
        );
    }

    #[test]
    fn test_reduce_booked_strict_without_unlabeled_lot_is_still_ambiguous() {
        // Two labelled lots and a spec naming neither: there is no unlabeled
        // lot for a booked spec to name, so nothing narrows.
        let cost = Cost::new(dec!(10), "EUR").with_date(date(2020, 9, 7));
        let mut inv = Inventory::new();
        for label in ["a", "b"] {
            inv.add(Position::with_cost(
                Amount::new(dec!(5), "X"),
                cost.clone().with_label(label),
            ));
        }
        let err = inv
            .reduce_booked(
                &Amount::new(dec!(-3), "X"),
                Some(&booked_spec(&cost)),
                BookingMethod::Strict,
            )
            .expect_err("no unlabeled lot to name");
        assert!(
            matches!(err, BookingError::AmbiguousMatch { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn test_reduce_strict_selling_every_matched_lot_is_not_ambiguous() {
        // The total-match exception, which beancount has too: consume every
        // matched lot and no lot survives to carry a date, so the choice
        // cannot be observed.
        let mut inv = Inventory::new();

        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 15)),
        ));
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(150.00), "USD").with_date(date(2024, 2, 15)),
        ));

        let result = inv
            .reduce(&Amount::new(dec!(-20), "AAPL"), None, BookingMethod::Strict)
            .expect("selling the whole matched set names no lot to choose");
        assert_eq!(inv.units("AAPL"), dec!(0));
        assert_eq!(result.cost_basis.unwrap().number, dec!(3000.00));
    }

    #[test]
    fn test_reduce_strict_multiple_match_total_match_exception() {
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(160.00), "USD").with_date(date(2024, 1, 15));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost2));

        // Selling exactly the entire inventory (10 + 5 = 15) is unambiguous
        // even with mixed costs — the user is liquidating the position.
        let result = inv
            .reduce(&Amount::new(dec!(-15), "AAPL"), None, BookingMethod::Strict)
            .expect("total-match exception should accept a full liquidation");

        assert_eq!(inv.units("AAPL"), dec!(0));
        // Cost basis = 10*150 + 5*160 = 1500 + 800 = 2300
        assert_eq!(result.cost_basis.unwrap().number, dec!(2300.00));
    }

    #[test]
    fn test_reduce_strict_with_spec() {
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(160.00), "USD").with_date(date(2024, 1, 15));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost2));

        // Reducing with cost spec should work
        let spec = CostSpec::empty().with_date(date(2024, 1, 1));
        let result = inv
            .reduce(
                &Amount::new(dec!(-3), "AAPL"),
                Some(&spec),
                BookingMethod::Strict,
            )
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(12)); // 7 + 5
        assert_eq!(result.cost_basis.unwrap().number, dec!(450.00)); // 3 * 150
    }

    #[test]
    fn test_reduce_fifo() {
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(150.00), "USD").with_date(date(2024, 2, 1));
        let cost3 = Cost::new(dec!(200.00), "USD").with_date(date(2024, 3, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost2));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost3));

        // FIFO should reduce from oldest (cost 100) first
        let result = inv
            .reduce(&Amount::new(dec!(-15), "AAPL"), None, BookingMethod::Fifo)
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(15));
        // Cost basis: 10 * 100 + 5 * 150 = 1000 + 750 = 1750
        assert_eq!(result.cost_basis.unwrap().number, dec!(1750.00));
    }

    #[test]
    fn test_reduce_lifo() {
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(150.00), "USD").with_date(date(2024, 2, 1));
        let cost3 = Cost::new(dec!(200.00), "USD").with_date(date(2024, 3, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost2));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost3));

        // LIFO should reduce from newest (cost 200) first
        let result = inv
            .reduce(&Amount::new(dec!(-15), "AAPL"), None, BookingMethod::Lifo)
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(15));
        // Cost basis: 10 * 200 + 5 * 150 = 2000 + 750 = 2750
        assert_eq!(result.cost_basis.unwrap().number, dec!(2750.00));
    }

    #[test]
    fn test_reduce_insufficient() {
        let mut inv = Inventory::new();
        let cost = Cost::new(dec!(150.00), "USD");
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost));

        let result = inv.reduce(&Amount::new(dec!(-15), "AAPL"), None, BookingMethod::Fifo);

        assert!(matches!(
            result,
            Err(BookingError::InsufficientUnits { .. })
        ));
    }

    #[test]
    fn test_book_value() {
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(100.00), "USD");
        let cost2 = Cost::new(dec!(150.00), "USD");

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost2));

        let book = inv.book_value("AAPL");
        assert_eq!(book.get("USD"), Some(&dec!(1750.00))); // 10*100 + 5*150
    }

    #[test]
    fn test_display() {
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(dec!(100), "USD")));

        let s = format!("{inv}");
        assert!(s.contains("100 USD"));
    }

    #[test]
    fn rejects_inconsistent_totals_before_changing_inventory() {
        for mut inv in [Inventory::new(), Inventory::new_shared()] {
            let lot = |n| Position::with_cost(Amount::new(n, "X"), Cost::new(dec!(10), "EUR"));
            inv.add_with_total(lot(dec!(3)), Some(dec!(30))).unwrap();
            for (units, total) in [(3, 31), (-3, 30), (0, 1)] {
                assert!(matches!(
                    inv.add_with_total(lot(Number::from(units)), Some(Number::from(total))),
                    Err(BookingError::InvalidLotTotal)
                ));
                assert_eq!(inv.units("X"), dec!(3));
                assert_eq!(inv.at_cost().units("EUR"), dec!(30));
            }
            assert!(
                inv.add_with_total(Position::simple(Amount::new(dec!(1), "X")), Some(dec!(1)))
                    .is_err()
            );
            inv.add_with_total(lot(dec!(-1)), Some(dec!(-10))).unwrap();
            assert_eq!(inv.at_cost().units("EUR"), dec!(20));
        }
    }

    #[test]
    fn at_cost_uses_a_lots_exact_total() {
        let per_unit = dec!(500) / dec!(3);
        let mut inv = Inventory::new();
        inv.add_with_total(
            Position::with_cost(
                Amount::new(dec!(3), "X"),
                Cost::new(per_unit.clone(), "USD"),
            ),
            Some(dec!(500)),
        )
        .unwrap();
        inv.add(Position::with_cost(
            Amount::new(dec!(2), "Y"),
            Cost::new(dec!(10), "USD"),
        ));
        let at_cost = inv.at_cost();
        assert_eq!(at_cost.units("USD"), dec!(520));
        assert_eq!(dec!(3) * per_unit, dec!(500), "the fixture's premise");
    }

    /// A store collected from positions holds them all, live and in order.
    #[test]
    fn a_collected_position_store_holds_every_position() {
        let positions = [
            Position::simple(Amount::new(dec!(1), "A")),
            Position::simple(Amount::new(dec!(2), "B")),
        ];
        let store: PositionStore = positions.iter().cloned().collect();
        assert_eq!(store.len(), 2);
        assert_eq!(store.iter().cloned().collect::<Vec<_>>(), positions);
    }

    /// Each way a `{*}` spec can disagree with its pool says which part, and
    /// the account wrapper adds the account (#2398).
    #[test]
    fn merge_spec_mismatch_messages() {
        let err = |detail| {
            BookingError::MergeSpecMismatch {
                currency: "X".into(),
                detail,
            }
            .with_account("Assets:Broker".into())
            .to_string()
        };
        let usd = |n| Amount::new(n, "USD");
        assert_eq!(
            err(MergeSpecMismatch::PerUnit {
                stated: usd(dec!(100.00)),
                pool: usd(dec!(110.00)),
            }),
            "Assets:Broker: {*} merge of X: the merged pool costs 110.00 USD per unit, \
             not the 100.00 USD the cost spec states"
        );
        assert_eq!(
            err(MergeSpecMismatch::Total {
                stated: usd(dec!(600.00)),
                pool: usd(dec!(550.00)),
            }),
            "Assets:Broker: {*} merge of X: the reduced units cost 550.00 USD at the merged \
             pool's price, not the total 600.00 USD the cost spec states"
        );
        assert_eq!(
            err(MergeSpecMismatch::Currency {
                stated: "EUR".into(),
                pool: "USD".into(),
            }),
            "Assets:Broker: {*} merge of X: the merged pool is held at a cost in USD, not the \
             EUR the cost spec states"
        );
        assert_eq!(
            err(MergeSpecMismatch::DateOrLabel {
                stated: "2024-01-01".into(),
            }),
            "Assets:Broker: {*} merge of X: the merge builds one lot with no date or label, so \
             the cost spec's 2024-01-01 describes no lot; remove it"
        );
        assert_eq!(
            err(MergeSpecMismatch::NoReduction { average: false }),
            "Assets:Broker: {*} merge of X: the posting reduces no lot, so there is no pool to \
             merge; remove the `*` (book the account AVERAGE to hold it at its average cost)"
        );
        assert_eq!(
            err(MergeSpecMismatch::NoReduction { average: true }),
            "Assets:Broker: {*} merge of X: the posting reduces no lot, so there is no pool to \
             merge; remove the `*` (the account books AVERAGE, which pools its lots on every sale \
             already)"
        );
        assert_eq!(
            err(MergeSpecMismatch::UnitsElided),
            "Assets:Broker: {*} merge of X: the posting's units are elided, and a merge is \
             booked before interpolation could solve them; write the units"
        );
        assert_eq!(
            err(MergeSpecMismatch::NoneBooking),
            "Assets:Broker: {*} merge of X: the account books NONE, which never reduces or \
             merges lots; remove the `*`"
        );
    }

    #[test]
    fn test_display_empty() {
        let inv = Inventory::new();
        assert_eq!(format!("{inv}"), "(empty)");
    }

    #[test]
    fn test_from_iterator() {
        let positions = vec![
            Position::simple(Amount::new(dec!(100), "USD")),
            Position::simple(Amount::new(dec!(50), "USD")),
        ];

        let inv = Inventory::from_positions(positions);
        assert_eq!(inv.units("USD"), dec!(150));
    }

    #[test]
    fn test_add_nets_a_negative_of_the_same_identity() {
        // Was `test_add_costed_positions_kept_separate`, which asserted that
        // costed lots never merge. Interchangeable lots are now one position
        // (#2118), so a negative of the same identity nets into it.
        let mut inv = Inventory::new();

        let cost = Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 1));

        // Buy 10 shares
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            cost.clone(),
        ));
        assert_eq!(inv.len(), 1);
        assert_eq!(inv.units("AAPL"), dec!(10));

        // A negative of the same identity nets into the lot: interchangeable
        // positions are one position (#2118). Netted to zero, the lot is
        // removed, as beancount removes it. It used to stay at zero units,
        // still counted as a positive holding, so a later sale read as reducing
        // it and failed with `No matching lot` (#2378).
        inv.add(Position::with_cost(Amount::new(dec!(-10), "AAPL"), cost));
        assert_eq!(inv.len(), 0, "a lot netted to zero is removed");
        assert_eq!(inv.units("AAPL"), dec!(0));
        assert!(
            !inv.is_reduced_by(
                &Amount::new(dec!(-1), "AAPL"),
                ReductionScope::CostBearingOnly
            ),
            "nothing is held, so nothing can be reduced",
        );
    }

    /// A deserialized inventory must report the same scale as one built by
    /// incremental `add`s.
    ///
    /// Both paths must preserve scale when the running sum crosses zero.
    ///
    /// Needs COST-BEARING lots. Cost-less positions coalesce into a single
    /// position, and one position cannot cross zero during the rebuild, so a
    /// simpler fixture passes either way and pins nothing.
    #[test]
    fn a_round_trip_reports_the_same_scale_as_incremental_adds() {
        let mut inv = Inventory::new();
        let lots = [
            (
                dec!(2.00),
                Cost::new(dec!(10.00), "USD").with_date(date(2024, 1, 1)),
            ),
            (
                dec!(-2.00),
                Cost::new(dec!(11.00), "USD").with_date(date(2024, 1, 2)),
            ),
            (
                dec!(1),
                Cost::new(dec!(12.00), "USD").with_date(date(2024, 1, 3)),
            ),
        ];
        for (units, cost) in lots {
            inv.add(Position::with_cost(Amount::new(units, "SH"), cost));
        }

        let built = inv.units("SH").to_string();
        assert_eq!(built, "1.00", "the incrementally-built total");

        let json = serde_json::to_string(&inv).expect("serializes");
        let round_tripped: Inventory = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(
            round_tripped.units("SH").to_string(),
            built,
            "a serde round-trip must not change the reported scale",
        );
    }

    /// The #2404 fuzz input's inventory: slots `[MAX - k, MAX, -MAX]` in that
    /// order, built by `add` with every running total in range. The third add
    /// merges into the FIRST slot, which is how slot order and operation order
    /// come apart.
    fn slots_whose_slot_order_prefix_is_wide() -> (Inventory, Number) {
        let cost =
            |d: NaiveDate| Cost::new(dec!(-0.0000000000000000000000000001), "USD").with_date(d);
        let k = dec!(10653859);
        let mut inv = Inventory::new();
        for (units, day) in [
            (-k.clone(), date(2020, 2, 2)),
            (Number::MAX, date(2022, 2, 2)),
            (-Number::MAX, date(2023, 2, 2)),
            (Number::MAX, date(2020, 2, 2)),
        ] {
            inv.add(Position::with_cost(Amount::new(units, "CORP"), cost(day)));
        }
        let slots: Vec<Number> = inv.positions().map(|p| p.units.number.clone()).collect();
        assert_eq!(
            slots,
            [Number::MAX - k.clone(), Number::MAX, -Number::MAX],
            "the first partial sum exceeds the compact range"
        );
        (inv, Number::MAX - k)
    }

    /// The intermediate sum exceeds the compact range before cancellation.
    #[test]
    fn a_rebuild_totals_slots_whose_slot_order_prefix_is_wide() {
        let (inv, total) = slots_whose_slot_order_prefix_is_wide();
        assert_eq!(inv.units("CORP"), total, "the total `add` kept");

        let json = serde_json::to_string(&inv).expect("serializes");
        let round_tripped: Inventory =
            serde_json::from_str(&json).expect("a valid inventory deserializes");
        assert_eq!(round_tripped.units("CORP"), total);
    }

    /// The path the fuzzer took: an operation fails, the undo log restores
    /// the slots, and the rebuild used to trip `rebuild_index`'s assertion (a
    /// debug panic; in release, a cleared `units_cache` left half rebuilt).
    #[test]
    fn a_rollback_restores_slots_whose_slot_order_prefix_is_wide() {
        let (mut inv, total) = slots_whose_slot_order_prefix_is_wide();
        inv.begin_undo();
        inv.add(Position::with_cost(
            Amount::new(dec!(-1), "CORP"),
            Cost::new(dec!(5), "USD").with_date(date(2024, 1, 1)),
        ));
        inv.rollback_undo();
        assert_eq!(inv.units("CORP"), total, "the rollback restores the total");
        assert_eq!(inv.positions().count(), 3);
    }

    /// Coalescing must not make a balance depend on the order it was built in.
    ///
    /// `rust_decimal` returns the other operand untouched when one side is
    /// zero, so a running total that passes through zero loses its scale and
    /// every later addend renders one scale narrower. The two inventories
    /// below hold the SAME multiset of amounts in a different order.
    ///
    /// Asserts on `to_string()`, not on `Number` equality: `==` compares
    /// value and ignores scale (`dec!(1) == dec!(1.00)`), so a value-level
    /// assertion here would pass against the bug it is pinning.
    #[test]
    fn coalescing_is_independent_of_the_order_amounts_arrive_in() {
        // Passes through 0.00 (scale 2), then takes a scale-0 addend.
        let zero_crossing_first = [dec!(-2.00), dec!(2.00), dec!(-1)];
        // Same amounts, no zero crossing before the scale-0 addend.
        let zero_crossing_last = [dec!(-1), dec!(-2.00), dec!(2.00)];

        let build = |amounts: &[Number]| {
            let mut inv = Inventory::new();
            for n in amounts {
                inv.add(Position::simple(Amount::new(n.clone(), "USD")));
            }
            inv
        };

        let a = build(&zero_crossing_first);
        let b = build(&zero_crossing_last);

        // The merged POSITION.
        assert_eq!(
            a.positions()
                .next()
                .expect("one position")
                .units
                .number
                .to_string(),
            "-1.00",
            "a total that passed through zero must keep the widest scale",
        );
        assert_eq!(
            b.positions()
                .next()
                .expect("one position")
                .units
                .number
                .to_string(),
            "-1.00",
        );

        // And the units CACHE, which is maintained separately and would
        // otherwise disagree with the position it summarizes.
        assert_eq!(a.units("USD").to_string(), "-1.00");
        assert_eq!(b.units("USD").to_string(), "-1.00");
    }

    #[test]
    fn test_add_costed_positions_net_units() {
        // Verify that units() correctly sums across all lots
        let mut inv = Inventory::new();

        let cost = Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 1));

        // Buy 10 shares
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            cost.clone(),
        ));

        // Adding a NEGATIVE position of the same identity nets into the lot
        // rather than sitting beside it. Interchangeable positions are one
        // position, and that is as true of a negative one as a positive one.
        //
        // Note this is `add`, not `reduce`: booking a sale goes through
        // `reduce`, which matches a lot and drains it. This path is for
        // callers assembling an inventory directly.
        inv.add(Position::with_cost(Amount::new(dec!(-3), "AAPL"), cost));
        assert_eq!(inv.len(), 1, "same identity nets into one position");
        assert_eq!(inv.units("AAPL"), dec!(7));
    }

    #[test]
    fn test_add_no_cancel_different_cost() {
        // Test that different costs don't cancel
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(160.00), "USD").with_date(date(2024, 1, 15));

        // Buy 10 shares at 150
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));

        // Sell 5 shares at 160 - should NOT cancel (different cost)
        inv.add(Position::with_cost(Amount::new(dec!(-5), "AAPL"), cost2));

        // Should have two separate lots
        assert_eq!(inv.len(), 2);
        assert_eq!(inv.units("AAPL"), dec!(5)); // 10 - 5 = 5 total
    }

    #[test]
    fn test_add_merges_same_identity() {
        // Two acquisitions agreeing on commodity, cost, cost currency, date
        // and label are INTERCHANGEABLE: no attribute the model records
        // separates them, so they are one position.
        //
        // This test previously asserted the opposite, that they stay separate.
        // Keeping them apart let the order they were WRITTEN decide which
        // units a later reduction consumed, so an unrelated lot written
        // between them moved a reported cost basis (#2118).
        let mut inv = Inventory::new();

        let cost = Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 1));

        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            cost.clone(),
        ));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost));

        assert_eq!(inv.len(), 1, "interchangeable lots are one position");
        assert_eq!(inv.units("AAPL"), dec!(15));
    }

    /// A LABEL makes otherwise identical lots distinct, so they do not merge.
    ///
    /// This is the boundary of the rule above: labels exist precisely to make
    /// two same-day, same-cost acquisitions addressable apart, and merging
    /// them would take that away.
    #[test]
    fn test_add_keeps_labelled_lots_separate() {
        let mut inv = Inventory::new();
        let at = |label: &str| {
            Cost::new(dec!(150.00), "USD")
                .with_date(date(2024, 1, 1))
                .with_label(label)
        };

        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            at("morning"),
        ));
        inv.add(Position::with_cost(
            Amount::new(dec!(5), "AAPL"),
            at("afternoon"),
        ));

        assert_eq!(inv.len(), 2, "labels keep the lots addressable apart");
        assert_eq!(inv.units("AAPL"), dec!(15));
    }

    /// A `Shared` store keeps a lot netted to zero, and a later merge still
    /// finds the lot after it.
    ///
    /// `add` removes a zero-netted cost lot only on the `Owned` backing
    /// (#2378). Removing from an imbl `Vector` shifts every later slot, while
    /// `cost_index` still names the old ones, so the next add of the lot that
    /// moved would miss it and open a second lot beside it.
    #[test]
    fn a_shared_store_keeps_a_zero_lot_so_later_merges_still_land() {
        let d = date(2024, 1, 1);
        let at = |n: Number, cost: Number| {
            Position::with_cost(Amount::new(n, "AAPL"), Cost::new(cost, "USD").with_date(d))
        };
        let mut inv = Inventory::new_shared();
        inv.add(at(dec!(10), dec!(100)));
        inv.add(at(dec!(5), dec!(120)));
        inv.add(at(dec!(-10), dec!(100)));
        inv.add(at(dec!(1), dec!(120)));

        let at_120: Vec<Number> = inv
            .positions()
            .filter(|p| p.cost.as_ref().is_some_and(|c| c.number == dec!(120)))
            .map(|p| p.units.number.clone())
            .collect();
        assert_eq!(at_120, vec![dec!(6)], "the 120 lot must absorb the buy");
        assert!(
            !inv.is_reduced_by(
                &Amount::new(dec!(1), "AAPL"),
                ReductionScope::CostBearingOnly
            ),
            "the zero lot left behind holds nothing",
        );
    }

    /// A cost that matches only lots of the posting's own sign adds to that
    /// side; one that matches an opposite lot, or nothing, still reduces
    /// (#2384).
    #[test]
    fn a_cost_matching_only_its_own_side_is_an_augmentation() {
        let d = date(2020, 1, 1);
        let lot = |n: Number, cost: Number| {
            Position::with_cost(Amount::new(n, "X"), Cost::new(cost, "USD").with_date(d))
        };
        let spec = |cost: Number| {
            CostSpec::empty()
                .with_number(crate::CostNumber::PerUnit { value: cost })
                .with_currency("USD")
        };
        let reduces = |inv: &Inventory, n: Number, spec: &CostSpec| {
            inv.is_booking_reduction(&Amount::new(n, "X"), Some(spec), BookingMethod::Strict)
        };

        // A short at 101 and a long at 102.
        let mut mixed = Inventory::new();
        mixed.add(lot(dec!(-2), dec!(101)));
        mixed.add(lot(dec!(5), dec!(102)));
        assert!(
            !reduces(&mixed, dec!(3), &spec(dec!(102))),
            "a buy at the long's cost adds to it"
        );
        assert!(
            !reduces(&mixed, dec!(-1), &spec(dec!(101))),
            "a sale at the short's cost adds to it"
        );
        // The same buy as booking leaves it, with its acquisition date filled
        // in: `apply` asks again of this form and must get the same answer.
        let booked = CostSpec {
            date: Some(date(2020, 1, 5)),
            ..spec(dec!(102))
        };
        assert!(
            !reduces(&mixed, dec!(3), &booked),
            "the booked form still adds"
        );
        assert!(
            reduces(&mixed, dec!(1), &spec(dec!(101))),
            "covering the short still reduces"
        );
        assert!(
            reduces(&mixed, dec!(-1), &CostSpec::default()),
            "`{{}}` matches the opposite side"
        );

        // Only one side held: a cost that matches nothing still reduces, so a
        // mistyped cost fails rather than opening a position.
        let mut long = Inventory::new();
        long.add(lot(dec!(10), dec!(100)));
        assert!(
            reduces(&long, dec!(-5), &spec(dec!(101))),
            "a mistyped sale still reduces"
        );
        let mut short = Inventory::new();
        short.add(lot(dec!(-2), dec!(101)));
        assert!(
            reduces(&short, dec!(3), &spec(dec!(102))),
            "no lot at 102 on either side"
        );

        // Both sides at one cost: the opposite side wins, a cover.
        let mut both = Inventory::new();
        both.add(lot(dec!(5), dec!(102)));
        both.add(Position::with_cost(
            Amount::new(dec!(-2), "X"),
            Cost::new(dec!(102), "USD").with_date(date(2020, 1, 2)),
        ));
        assert!(
            reduces(&both, dec!(1), &spec(dec!(102))),
            "matches the short, so covers it"
        );

        // A spec naming no cost stays a reduction even on a mixed account, so
        // a mistyped lot date or label still fails instead of opening a
        // position. The short at 101 is the only own-side lot here.
        let date_only = CostSpec {
            date: Some(date(2020, 1, 9)),
            ..CostSpec::empty()
        };
        assert!(
            reduces(&mixed, dec!(-1), &date_only),
            "a date-only sale still reduces"
        );
        let label_only = CostSpec::empty().with_label("typo");
        assert!(
            reduces(&mixed, dec!(-1), &label_only),
            "a label-only sale still reduces"
        );

        // On the own side a label is the new lot's, like its date, so it is
        // not compared: a buy labeled "new" still adds beside a long labeled
        // "old".
        let mut labeled = Inventory::new();
        labeled.add(lot(dec!(-2), dec!(101)));
        labeled.add(Position::with_cost(
            Amount::new(dec!(5), "X"),
            Cost::new(dec!(102), "USD").with_date(d).with_label("old"),
        ));
        assert!(
            !reduces(&labeled, dec!(3), &spec(dec!(102)).with_label("new")),
            "the buy's own label does not stop it adding to the long side",
        );

        // Only lots of the posting's own commodity, with a cost and units,
        // are its side. A long of another commodity at 102 is not; nor is an
        // X lot netted to zero at 102, which a shared store keeps (#2378).
        let mut other_commodity = Inventory::new();
        other_commodity.add(lot(dec!(-2), dec!(101)));
        other_commodity.add(lot(dec!(5), dec!(100)));
        other_commodity.add(Position::with_cost(
            Amount::new(dec!(5), "Y"),
            Cost::new(dec!(102), "USD").with_date(d),
        ));
        assert!(
            reduces(&other_commodity, dec!(3), &spec(dec!(102))),
            "a Y lot at 102 is not X's own side",
        );
        let mut zero = Inventory::new_shared();
        zero.add(lot(dec!(-2), dec!(101)));
        zero.add(lot(dec!(5), dec!(100)));
        zero.add(lot(dec!(5), dec!(102)));
        zero.add(lot(dec!(-5), dec!(102)));
        assert!(
            zero.positions().any(|p| p.units.number.is_zero()),
            "the fixture must hold the zero lot, or this proves nothing",
        );
        assert!(
            reduces(&zero, dec!(3), &spec(dec!(102))),
            "a lot netted to zero at 102 holds nothing to add beside",
        );

        // NONE never reduces, whatever the spec.
        assert!(!mixed.is_booking_reduction(
            &Amount::new(dec!(1), "X"),
            Some(&spec(dec!(101))),
            BookingMethod::None
        ));
    }

    #[test]
    fn test_merge_nets_the_same_identity() {
        // Was `test_merge_keeps_lots_separate`. See #2118: interchangeable
        // lots are one position, so merging two inventories holding the same
        // identity yields one, not two.
        let mut inv1 = Inventory::new();
        let mut inv2 = Inventory::new();

        let cost = Cost::new(dec!(150.00), "USD").with_date(date(2024, 1, 1));

        // inv1: buy 10 shares
        inv1.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            cost.clone(),
        ));

        // inv2: sell 10 shares
        inv2.add(Position::with_cost(Amount::new(dec!(-10), "AAPL"), cost));

        // `merge` adds each of the other inventory's positions, so the same
        // identity lands in the same position rather than beside it. Net units
        // are unchanged either way; what changes is that the result no longer
        // depends on which inventory a lot came from.
        inv1.merge(&inv2);
        assert_eq!(
            inv1.len(),
            0,
            "the same identity nets to zero and is removed"
        );
        assert_eq!(inv1.units("AAPL"), dec!(0));
    }

    // ====================================================================
    // Phase 2: Additional Coverage Tests for Booking Methods
    // ====================================================================

    #[test]
    fn test_hifo_with_tie_breaking() {
        // When multiple lots have the same cost, HIFO should use insertion order
        let mut inv = Inventory::new();

        // Three lots with same cost but different dates
        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 2, 1));
        let cost3 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 3, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost2));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost3));

        // Tied on cost, so only the tiebreak can decide: insertion order,
        // oldest slot first.
        let result = inv
            .reduce(&Amount::new(dec!(-15), "AAPL"), None, BookingMethod::Hifo)
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(15));
        // All at same cost, so 15 * 100 = 1500. This says nothing about WHICH
        // lots were taken — every lot here has the same cost, so units and
        // basis are identical under any tiebreak. Kept as a sanity check, but
        // the assertions that give this test its name are the ones below: with
        // only these two, it passed with the tiebreak reversed at every sort
        // site (#2115).
        assert_eq!(result.cost_basis.unwrap().number, dec!(1500.00));

        // 10 from the first lot, then 5 from the second — by lot DATE, which
        // is the only thing distinguishing them.
        assert_eq!(
            result
                .matched
                .iter()
                .map(|p| (p.cost.as_ref().unwrap().date.unwrap(), p.units.number.abs()))
                .collect::<Vec<_>>(),
            vec![(date(2024, 1, 1), dec!(10)), (date(2024, 2, 1), dec!(5))],
            "HIFO must break a cost tie by insertion order, oldest slot first",
        );
    }

    #[test]
    fn test_hifo_with_different_costs() {
        // HIFO should reduce highest cost lots first
        let mut inv = Inventory::new();

        let cost_low = Cost::new(dec!(50.00), "USD").with_date(date(2024, 1, 1));
        let cost_mid = Cost::new(dec!(100.00), "USD").with_date(date(2024, 2, 1));
        let cost_high = Cost::new(dec!(200.00), "USD").with_date(date(2024, 3, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost_low));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost_mid));
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            cost_high,
        ));

        // Reduce 15 shares - should take from highest cost (200) first
        let result = inv
            .reduce(&Amount::new(dec!(-15), "AAPL"), None, BookingMethod::Hifo)
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(15));
        // 10 * 200 + 5 * 100 = 2000 + 500 = 2500
        assert_eq!(result.cost_basis.unwrap().number, dec!(2500.00));
    }

    #[test]
    fn test_average_booking_with_pre_existing_positions() {
        let mut inv = Inventory::new();

        // Add two lots with different costs
        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(200.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost2));

        // Total: 20 shares, total cost = 10*100 + 10*200 = 3000, avg = 150/share
        // Reduce 5 shares using AVERAGE
        let result = inv
            .reduce(&Amount::new(dec!(-5), "AAPL"), None, BookingMethod::Average)
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(15));
        // Cost basis for 5 shares at average 150 = 750
        assert_eq!(result.cost_basis.unwrap().number, dec!(750.00));
    }

    #[test]
    fn test_average_booking_reduces_all() {
        let mut inv = Inventory::new();

        let cost = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost));

        // Reduce all shares
        let result = inv
            .reduce(
                &Amount::new(dec!(-10), "AAPL"),
                None,
                BookingMethod::Average,
            )
            .unwrap();

        assert!(inv.is_empty() || inv.units("AAPL").is_zero());
        assert_eq!(result.cost_basis.unwrap().number, dec!(1000.00));
    }

    #[test]
    fn test_none_booking_augmentation() {
        // NONE booking with same-sign amounts should augment, not reduce
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(dec!(100), "USD")));

        // Adding more (same sign) - this is an augmentation
        let result = inv
            .reduce(&Amount::new(dec!(50), "USD"), None, BookingMethod::None)
            .unwrap();

        assert_eq!(inv.units("USD"), dec!(150));
        assert!(result.matched.is_empty()); // No lots matched for augmentation
        assert!(result.cost_basis.is_none());
    }

    #[test]
    fn test_none_booking_reduction() {
        // NONE booking with opposite-sign should reduce
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(dec!(100), "USD")));

        let result = inv
            .reduce(&Amount::new(dec!(-30), "USD"), None, BookingMethod::None)
            .unwrap();

        assert_eq!(inv.units("USD"), dec!(70));
        assert!(!result.matched.is_empty());
    }

    #[test]
    fn test_none_booking_shorts_past_zero() {
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(dec!(100), "USD")));

        // NONE performs no booking: reducing past the balance shorts instead
        // of erroring (#1686 — previously InsufficientUnits, inconsistent
        // with the zero-balance case, NONECorrect.tla, and beancount NONE).
        let result = inv.reduce(&Amount::new(dec!(-150), "USD"), None, BookingMethod::None);

        assert!(result.is_ok(), "NONE must allow shorting: {result:?}");
        assert_eq!(inv.units("USD"), dec!(-50));
    }

    #[test]
    fn test_booking_error_no_matching_lot() {
        let mut inv = Inventory::new();

        // Add a lot with specific cost
        let cost = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost));

        // Try to reduce with a cost spec that doesn't match
        let wrong_spec = CostSpec::empty().with_date(date(2024, 12, 31));
        let result = inv.reduce(
            &Amount::new(dec!(-5), "AAPL"),
            Some(&wrong_spec),
            BookingMethod::Strict,
        );

        assert!(matches!(result, Err(BookingError::NoMatchingLot { .. })));
    }

    #[test]
    fn test_booking_error_insufficient_units() {
        let mut inv = Inventory::new();

        let cost = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost));

        // Try to reduce more than available
        let result = inv.reduce(&Amount::new(dec!(-20), "AAPL"), None, BookingMethod::Fifo);

        match result {
            Err(BookingError::InsufficientUnits {
                requested,
                available,
                ..
            }) => {
                assert_eq!(requested, dec!(20));
                assert_eq!(available, dec!(10));
            }
            _ => panic!("Expected InsufficientUnits error"),
        }
    }

    #[test]
    fn test_strict_with_size_exact_match() {
        let mut inv = Inventory::new();

        // Add two lots with same cost but different sizes
        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost2));

        // Reduce exactly 5 - should match the 5-share lot
        let result = inv
            .reduce(
                &Amount::new(dec!(-5), "AAPL"),
                None,
                BookingMethod::StrictWithSize,
            )
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(10));
        assert_eq!(result.cost_basis.unwrap().number, dec!(500.00));
    }

    #[test]
    fn test_strict_with_size_total_match() {
        let mut inv = Inventory::new();

        // Add two lots
        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost2));

        // Reduce exactly 15 (total) - should succeed via total match exception
        let result = inv
            .reduce(
                &Amount::new(dec!(-15), "AAPL"),
                None,
                BookingMethod::StrictWithSize,
            )
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(0));
        assert_eq!(result.cost_basis.unwrap().number, dec!(1500.00));
    }

    #[test]
    fn test_strict_with_size_ambiguous() {
        let mut inv = Inventory::new();

        // Add two lots of same size and cost
        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost2));

        // Reduce 7 shares - doesn't match either lot exactly, not total
        let result = inv.reduce(
            &Amount::new(dec!(-7), "AAPL"),
            None,
            BookingMethod::StrictWithSize,
        );

        assert!(matches!(result, Err(BookingError::AmbiguousMatch { .. })));
    }

    #[test]
    fn test_short_position() {
        // Test short selling (negative positions)
        let mut inv = Inventory::new();

        // Short 10 shares
        let cost = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        inv.add(Position::with_cost(Amount::new(dec!(-10), "AAPL"), cost));

        assert_eq!(inv.units("AAPL"), dec!(-10));
        assert!(!inv.is_empty());
    }

    #[test]
    fn test_at_cost() {
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(150.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost2));
        inv.add(Position::simple(Amount::new(dec!(100), "USD")));

        let at_cost = inv.at_cost();

        // AAPL converted: 10*100 + 5*150 = 1000 + 750 = 1750 USD
        // Plus 100 USD simple position = 1850 USD total
        assert_eq!(at_cost.units("USD"), dec!(1850));
        assert_eq!(at_cost.units("AAPL"), dec!(0)); // No AAPL in cost view
    }

    #[test]
    fn test_at_units() {
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(150.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost2));

        let at_units = inv.at_units();

        // All AAPL lots merged
        assert_eq!(at_units.units("AAPL"), dec!(15));
        // Should only have one position after aggregation
        assert_eq!(at_units.len(), 1);
    }

    #[test]
    fn test_add_empty_position() {
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(dec!(0), "USD")));

        assert!(inv.is_empty());
        assert_eq!(inv.len(), 0);
    }

    #[test]
    fn test_compact() {
        let mut inv = Inventory::new();

        let cost = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost));

        // Reduce all
        inv.reduce(&Amount::new(dec!(-10), "AAPL"), None, BookingMethod::Fifo)
            .unwrap();

        // Compact to remove empty positions
        inv.compact();
        assert!(inv.is_empty());
        assert_eq!(inv.len(), 0);
    }

    #[test]
    fn test_booking_method_from_str() {
        assert_eq!(
            BookingMethod::from_str("STRICT").unwrap(),
            BookingMethod::Strict
        );
        assert_eq!(
            BookingMethod::from_str("fifo").unwrap(),
            BookingMethod::Fifo
        );
        assert_eq!(
            BookingMethod::from_str("LIFO").unwrap(),
            BookingMethod::Lifo
        );
        assert_eq!(
            BookingMethod::from_str("Hifo").unwrap(),
            BookingMethod::Hifo
        );
        assert_eq!(
            BookingMethod::from_str("AVERAGE").unwrap(),
            BookingMethod::Average
        );
        assert_eq!(
            BookingMethod::from_str("NONE").unwrap(),
            BookingMethod::None
        );
        assert_eq!(
            BookingMethod::from_str("strict_with_size").unwrap(),
            BookingMethod::StrictWithSize
        );
        assert!(BookingMethod::from_str("INVALID").is_err());
    }

    #[test]
    fn test_booking_method_display() {
        assert_eq!(format!("{}", BookingMethod::Strict), "STRICT");
        assert_eq!(format!("{}", BookingMethod::Fifo), "FIFO");
        assert_eq!(format!("{}", BookingMethod::Lifo), "LIFO");
        assert_eq!(format!("{}", BookingMethod::Hifo), "HIFO");
        assert_eq!(format!("{}", BookingMethod::Average), "AVERAGE");
        assert_eq!(format!("{}", BookingMethod::None), "NONE");
        assert_eq!(
            format!("{}", BookingMethod::StrictWithSize),
            "STRICT_WITH_SIZE"
        );
    }

    #[test]
    fn test_booking_error_display() {
        let err = BookingError::AmbiguousMatch {
            num_matches: 3,
            currency: "AAPL".into(),
        };
        assert!(format!("{err}").contains("3 lots match"));

        let err = BookingError::NoMatchingLot {
            currency: "AAPL".into(),
            cost_spec: CostSpec::empty(),
        };
        assert!(format!("{err}").contains("No matching lot"));

        let err = BookingError::InsufficientUnits {
            currency: "AAPL".into(),
            requested: dec!(100),
            available: dec!(50),
        };
        assert!(format!("{err}").contains("requested 100"));
        assert!(format!("{err}").contains("available 50"));

        let err = BookingError::CurrencyMismatch {
            expected: "USD".into(),
            got: "EUR".into(),
        };
        assert!(format!("{err}").contains("expected USD"));
        assert!(format!("{err}").contains("got EUR"));
    }

    #[test]
    fn test_book_value_multiple_currencies() {
        let mut inv = Inventory::new();

        // Cost in USD
        let cost_usd = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost_usd));

        // Cost in EUR
        let cost_eur = Cost::new(dec!(90.00), "EUR").with_date(date(2024, 2, 1));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost_eur));

        let book = inv.book_value("AAPL");
        assert_eq!(book.get("USD"), Some(&dec!(1000.00)));
        assert_eq!(book.get("EUR"), Some(&dec!(450.00)));
    }

    #[test]
    fn test_reduce_hifo_insufficient_units() {
        let mut inv = Inventory::new();

        let cost = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost));

        let result = inv.reduce(&Amount::new(dec!(-20), "AAPL"), None, BookingMethod::Hifo);

        assert!(matches!(
            result,
            Err(BookingError::InsufficientUnits { .. })
        ));
    }

    #[test]
    fn test_reduce_average_insufficient_units() {
        let mut inv = Inventory::new();

        let cost = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost));

        let result = inv.reduce(
            &Amount::new(dec!(-20), "AAPL"),
            None,
            BookingMethod::Average,
        );

        assert!(matches!(
            result,
            Err(BookingError::InsufficientUnits { .. })
        ));
    }

    #[test]
    fn test_reduce_average_empty_inventory() {
        let mut inv = Inventory::new();

        let result = inv.reduce(
            &Amount::new(dec!(-10), "AAPL"),
            None,
            BookingMethod::Average,
        );

        assert!(matches!(
            result,
            Err(BookingError::InsufficientUnits { .. })
        ));
    }

    #[test]
    fn test_reduce_merge_operator() {
        // {*} merge: two lots merged into weighted-average, then reduced
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(150), "USD"),
        ));
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(160), "USD"),
        ));

        let merge_spec = CostSpec::empty().with_merge();
        let result = inv
            .reduce(
                &Amount::new(dec!(-5), "AAPL"),
                Some(&merge_spec),
                BookingMethod::Strict,
            )
            .expect("merge reduction should succeed");

        // Cost basis: 5 units * 155 USD average = 775 USD
        assert_eq!(result.cost_basis, Some(Amount::new(dec!(775), "USD")));

        // Inventory should have a single merged lot with 15 remaining @ 155
        assert_eq!(inv.positions.len(), 1);
        // Through the iterator, not a raw slot: the merged lot is appended
        // after the tombstoned originals, and the iterator is what every
        // consumer sees.
        let merged = inv.positions().next().expect("one merged lot");
        assert_eq!(merged.units.number, dec!(15));
        let cost = merged.cost.as_ref().expect("should have cost");
        assert_eq!(cost.number, dec!(155));
    }

    #[test]
    fn test_reduce_merge_insufficient_units() {
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(150), "USD"),
        ));

        let merge_spec = CostSpec::empty().with_merge();
        let result = inv.reduce(
            &Amount::new(dec!(-20), "AAPL"),
            Some(&merge_spec),
            BookingMethod::Strict,
        );

        assert!(matches!(
            result,
            Err(BookingError::InsufficientUnits { .. })
        ));
    }

    #[test]
    fn test_reduce_merge_sells_all() {
        // Merge and sell entire position
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(150), "USD"),
        ));
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(160), "USD"),
        ));

        let merge_spec = CostSpec::empty().with_merge();
        let result = inv
            .reduce(
                &Amount::new(dec!(-20), "AAPL"),
                Some(&merge_spec),
                BookingMethod::Strict,
            )
            .expect("merge reduction should succeed");

        // Cost basis: 20 * 155 = 3100 USD
        assert_eq!(result.cost_basis, Some(Amount::new(dec!(3100), "USD")));

        // Inventory should be empty
        assert!(inv.positions.is_empty() || inv.positions.iter().all(Position::is_empty));
    }

    #[test]
    fn test_reduce_merge_single_lot() {
        // {*} with a single lot should work trivially
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(150), "USD"),
        ));

        let merge_spec = CostSpec::empty().with_merge();
        let result = inv
            .reduce(
                &Amount::new(dec!(-3), "AAPL"),
                Some(&merge_spec),
                BookingMethod::Strict,
            )
            .expect("single-lot merge should succeed");

        assert_eq!(result.cost_basis, Some(Amount::new(dec!(450), "USD")));
        assert_eq!(inv.positions.len(), 1);
        // Iterator, not a raw slot: the merged lot is appended after the
        // tombstoned originals.
        let merged = inv.positions().next().expect("one merged lot");
        assert_eq!(merged.units.number, dec!(7));
    }

    #[test]
    fn test_reduce_merge_three_lots() {
        // {*} with three lots at different costs
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(100), "USD"),
        ));
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(150), "USD"),
        ));
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(200), "USD"),
        ));

        // Average cost: (1000 + 1500 + 2000) / 30 = 150 USD
        let merge_spec = CostSpec::empty().with_merge();
        let result = inv
            .reduce(
                &Amount::new(dec!(-6), "AAPL"),
                Some(&merge_spec),
                BookingMethod::Strict,
            )
            .expect("three-lot merge should succeed");

        assert_eq!(result.cost_basis, Some(Amount::new(dec!(900), "USD")));
        assert_eq!(inv.positions.len(), 1);
        // Iterator, not a raw slot: the merged lot is appended after the
        // tombstoned originals.
        let merged = inv.positions().next().expect("one merged lot");
        assert_eq!(merged.units.number, dec!(24));
        let cost = merged.cost.as_ref().expect("should have cost");
        assert_eq!(cost.number, dec!(150));
    }

    #[test]
    fn test_reduce_merge_mixed_cost_currencies_errors() {
        // Lots with different cost currencies cannot be merged
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(150), "USD"),
        ));
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(130), "EUR"),
        ));

        let merge_spec = CostSpec::empty().with_merge();
        let result = inv.reduce(
            &Amount::new(dec!(-5), "AAPL"),
            Some(&merge_spec),
            BookingMethod::Strict,
        );

        assert!(
            matches!(result, Err(BookingError::CurrencyMismatch { .. })),
            "expected CurrencyMismatch, got {result:?}"
        );
    }

    #[test]
    fn test_reduce_merge_empty_inventory() {
        let mut inv = Inventory::new();

        let merge_spec = CostSpec::empty().with_merge();
        let result = inv.reduce(
            &Amount::new(dec!(-5), "AAPL"),
            Some(&merge_spec),
            BookingMethod::Strict,
        );

        assert!(matches!(
            result,
            Err(BookingError::InsufficientUnits { .. })
        ));
    }

    #[test]
    fn test_inventory_display_sorted() {
        let mut inv = Inventory::new();

        // Add in non-alphabetical order
        inv.add(Position::simple(Amount::new(dec!(100), "USD")));
        inv.add(Position::simple(Amount::new(dec!(50), "EUR")));
        inv.add(Position::simple(Amount::new(dec!(10), "AAPL")));

        let display = format!("{inv}");

        // Should be sorted alphabetically: AAPL, EUR, USD
        let aapl_pos = display.find("AAPL").unwrap();
        let eur_pos = display.find("EUR").unwrap();
        let usd_pos = display.find("USD").unwrap();

        assert!(aapl_pos < eur_pos);
        assert!(eur_pos < usd_pos);
    }

    #[test]
    fn test_inventory_with_cost_display_sorted() {
        let mut inv = Inventory::new();

        // Add same currency with different costs
        let cost_high = Cost::new(dec!(200.00), "USD").with_date(date(2024, 1, 1));
        let cost_low = Cost::new(dec!(100.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            cost_high,
        ));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost_low));

        let display = format!("{inv}");

        // Both positions should be in the output
        assert!(display.contains("AAPL"));
        assert!(display.contains("100"));
        assert!(display.contains("200"));
    }

    #[test]
    fn test_reduce_hifo_no_matching_lot() {
        let mut inv = Inventory::new();

        // No AAPL positions
        inv.add(Position::simple(Amount::new(dec!(100), "USD")));

        let result = inv.reduce(&Amount::new(dec!(-10), "AAPL"), None, BookingMethod::Hifo);

        assert!(matches!(result, Err(BookingError::NoMatchingLot { .. })));
    }

    #[test]
    fn test_fifo_respects_dates() {
        // Ensure FIFO uses acquisition date, not insertion order
        let mut inv = Inventory::new();

        // Add newer lot first (out of order)
        let cost_new = Cost::new(dec!(200.00), "USD").with_date(date(2024, 3, 1));
        let cost_old = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost_new));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost_old));

        // FIFO should reduce from oldest (cost 100) first
        let result = inv
            .reduce(&Amount::new(dec!(-5), "AAPL"), None, BookingMethod::Fifo)
            .unwrap();

        // Should use cost from oldest lot (100)
        assert_eq!(result.cost_basis.unwrap().number, dec!(500.00));
    }

    #[test]
    fn test_lifo_respects_dates() {
        // Ensure LIFO uses acquisition date, not insertion order
        let mut inv = Inventory::new();

        // Add older lot first
        let cost_old = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost_new = Cost::new(dec!(200.00), "USD").with_date(date(2024, 3, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost_old));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost_new));

        // LIFO should reduce from newest (cost 200) first
        let result = inv
            .reduce(&Amount::new(dec!(-5), "AAPL"), None, BookingMethod::Lifo)
            .unwrap();

        // Should use cost from newest lot (200)
        assert_eq!(result.cost_basis.unwrap().number, dec!(1000.00));
    }

    // =========================================================================
    // Booking method coverage tests
    //
    // These tests cover gaps identified during the spring 2026 audit:
    // - STRICT_WITH_SIZE: cost spec + exact-size, multiple exact-size matches
    // - HIFO: multi-lot ordering, partial reduction, cost spec filtering
    // - AVERAGE: weighted average with different costs, partial reduction preserves cost
    // - NONE: with cost positions, short position reduction
    // =========================================================================

    // --- STRICT_WITH_SIZE ---

    #[test]
    fn test_strict_with_size_different_costs_exact_match() {
        // When lots have different costs but one matches the reduction size exactly,
        // STRICT_WITH_SIZE should pick that lot instead of raising AmbiguousMatch
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(200.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(7), "AAPL"), cost2));

        // Reduce exactly 7 - should match the 7-share lot at cost 200
        let result = inv
            .reduce(
                &Amount::new(dec!(-7), "AAPL"),
                None,
                BookingMethod::StrictWithSize,
            )
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(10));
        assert_eq!(result.cost_basis.unwrap().number, dec!(1400.00)); // 7 * 200
    }

    #[test]
    fn test_strict_with_size_multiple_exact_matches_picks_oldest() {
        // When multiple lots have the exact same size, STRICT_WITH_SIZE should
        // pick the oldest one (first in index order)
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(200.00), "USD").with_date(date(2024, 6, 1));

        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost2));

        // Both lots are size 5 — should pick the first (oldest) one
        let result = inv
            .reduce(
                &Amount::new(dec!(-5), "AAPL"),
                None,
                BookingMethod::StrictWithSize,
            )
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(5));
        // Should use cost from the oldest lot (100)
        assert_eq!(result.cost_basis.unwrap().number, dec!(500.00));
    }

    #[test]
    fn test_strict_with_size_with_cost_spec() {
        // Cost spec should filter lots before exact-size matching
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(200.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost2));

        // With cost spec filtering to the 200 USD lot, should find unique match
        let spec = CostSpec::empty().with_number(crate::CostNumber::PerUnit {
            value: dec!(200.00),
        });
        let result = inv
            .reduce(
                &Amount::new(dec!(-5), "AAPL"),
                Some(&spec),
                BookingMethod::StrictWithSize,
            )
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(15));
        assert_eq!(result.cost_basis.unwrap().number, dec!(1000.00)); // 5 * 200
    }

    // --- HIFO ---

    #[test]
    fn test_hifo_reduces_highest_cost_first() {
        // HIFO should reduce the highest-cost lot first, regardless of date
        let mut inv = Inventory::new();

        let cost_low = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost_mid = Cost::new(dec!(150.00), "USD").with_date(date(2024, 2, 1));
        let cost_high = Cost::new(dec!(200.00), "USD").with_date(date(2024, 3, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost_low));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost_mid));
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            cost_high,
        ));

        // Reduce 5 — should come from highest cost lot (200)
        let result = inv
            .reduce(&Amount::new(dec!(-5), "AAPL"), None, BookingMethod::Hifo)
            .unwrap();

        assert_eq!(result.cost_basis.unwrap().number, dec!(1000.00)); // 5 * 200
        assert_eq!(inv.units("AAPL"), dec!(25));
    }

    #[test]
    fn test_hifo_spans_multiple_lots() {
        // When reducing more than the highest-cost lot holds, HIFO should
        // continue to the next highest
        let mut inv = Inventory::new();

        let cost_low = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost_high = Cost::new(dec!(200.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost_low));
        inv.add(Position::with_cost(Amount::new(dec!(5), "AAPL"), cost_high));

        // Reduce 8: 5 from high (200) + 3 from low (100)
        let result = inv
            .reduce(&Amount::new(dec!(-8), "AAPL"), None, BookingMethod::Hifo)
            .unwrap();

        // Cost basis: 5*200 + 3*100 = 1300
        assert_eq!(result.cost_basis.unwrap().number, dec!(1300.00));
        assert_eq!(inv.units("AAPL"), dec!(2));
    }

    #[test]
    fn test_hifo_with_cost_spec_filter() {
        // Cost spec should filter lots before HIFO ordering
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(200.00), "EUR").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost2));

        // Filter to USD lots only
        let spec = CostSpec::empty().with_currency("USD");
        let result = inv
            .reduce(
                &Amount::new(dec!(-5), "AAPL"),
                Some(&spec),
                BookingMethod::Hifo,
            )
            .unwrap();

        assert_eq!(result.cost_basis.unwrap().number, dec!(500.00)); // 5 * 100 USD
    }

    #[test]
    fn test_hifo_short_position() {
        // HIFO with short positions: covering shorts should work correctly
        let mut inv = Inventory::new();

        let cost_low = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost_high = Cost::new(dec!(200.00), "USD").with_date(date(2024, 2, 1));

        // Short positions (negative units)
        inv.add(Position::with_cost(
            Amount::new(dec!(-10), "AAPL"),
            cost_low,
        ));
        inv.add(Position::with_cost(
            Amount::new(dec!(-10), "AAPL"),
            cost_high,
        ));

        // Cover 5 shares (positive = reduce short position)
        // HIFO should pick the highest-cost short lot (200)
        let result = inv
            .reduce(&Amount::new(dec!(5), "AAPL"), None, BookingMethod::Hifo)
            .unwrap();

        assert_eq!(result.cost_basis.unwrap().number, dec!(1000.00)); // 5 * 200
        assert_eq!(inv.units("AAPL"), dec!(-15));
    }

    // --- AVERAGE ---

    #[test]
    fn test_average_weighted_cost() {
        // AVERAGE should compute weighted average across lots with different costs
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(200.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost2));

        // Average cost = (10*100 + 10*200) / 20 = 150
        let result = inv
            .reduce(&Amount::new(dec!(-5), "AAPL"), None, BookingMethod::Average)
            .unwrap();

        // Cost basis: 5 * 150 = 750
        assert_eq!(result.cost_basis.unwrap().number, dec!(750.00));
        assert_eq!(inv.units("AAPL"), dec!(15));
    }

    #[test]
    fn test_average_merges_into_single_position() {
        // After AVERAGE reduction, inventory should have a single simple position
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(200.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost2));

        inv.reduce(&Amount::new(dec!(-5), "AAPL"), None, BookingMethod::Average)
            .unwrap();

        // Should have exactly one AAPL position remaining
        let aapl_positions: Vec<_> = inv
            .positions
            .iter()
            .filter(|p| p.units.currency.as_ref() == "AAPL")
            .collect();
        assert_eq!(aapl_positions.len(), 1);
        assert_eq!(aapl_positions[0].units.number, dec!(15));
    }

    #[test]
    fn test_average_uneven_lots() {
        // Weighted average with unequal lot sizes
        let mut inv = Inventory::new();

        let cost1 = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost2 = Cost::new(dec!(200.00), "USD").with_date(date(2024, 2, 1));

        inv.add(Position::with_cost(Amount::new(dec!(30), "AAPL"), cost1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost2));

        // Average cost = (30*100 + 10*200) / 40 = 5000/40 = 125
        let result = inv
            .reduce(
                &Amount::new(dec!(-10), "AAPL"),
                None,
                BookingMethod::Average,
            )
            .unwrap();

        assert_eq!(result.cost_basis.unwrap().number, dec!(1250.00)); // 10 * 125
    }

    // --- NONE ---

    #[test]
    fn test_none_booking_with_cost_positions() {
        // NONE booking should work even when positions have costs
        let mut inv = Inventory::new();

        let cost = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost));

        let result = inv
            .reduce(&Amount::new(dec!(-5), "AAPL"), None, BookingMethod::None)
            .unwrap();

        assert_eq!(inv.units("AAPL"), dec!(5));
        // NONE delegates to reduce_ordered (FIFO) internally, so cost basis is computed
        assert!(result.cost_basis.is_some());
        assert_eq!(result.cost_basis.unwrap().number, dec!(500.00));
    }

    #[test]
    fn test_none_booking_short_cover() {
        // Covering a short position with NONE booking
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(dec!(-100), "USD")));

        // Positive amount should reduce the negative position
        let result = inv
            .reduce(&Amount::new(dec!(30), "USD"), None, BookingMethod::None)
            .unwrap();

        assert_eq!(inv.units("USD"), dec!(-70));
        assert!(!result.matched.is_empty());
    }

    #[test]
    fn test_none_booking_empty_inventory_augments() {
        // NONE booking on empty inventory should augment
        let mut inv = Inventory::new();

        let result = inv
            .reduce(&Amount::new(dec!(50), "USD"), None, BookingMethod::None)
            .unwrap();

        assert_eq!(inv.units("USD"), dec!(50));
        assert!(result.matched.is_empty()); // Augmentation, not reduction
    }

    // --- Cross-method: short positions ---

    #[test]
    fn test_fifo_short_position_cover() {
        // FIFO: cover short positions (oldest short first)
        let mut inv = Inventory::new();

        let cost_old = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost_new = Cost::new(dec!(200.00), "USD").with_date(date(2024, 3, 1));

        inv.add(Position::with_cost(
            Amount::new(dec!(-10), "AAPL"),
            cost_old,
        ));
        inv.add(Position::with_cost(
            Amount::new(dec!(-10), "AAPL"),
            cost_new,
        ));

        // Cover 5 shares — FIFO should pick oldest short (cost 100)
        let result = inv
            .reduce(&Amount::new(dec!(5), "AAPL"), None, BookingMethod::Fifo)
            .unwrap();

        assert_eq!(result.cost_basis.unwrap().number, dec!(500.00)); // 5 * 100
        assert_eq!(inv.units("AAPL"), dec!(-15));
    }

    #[test]
    fn test_lifo_short_position_cover() {
        // LIFO: cover short positions (newest short first)
        let mut inv = Inventory::new();

        let cost_old = Cost::new(dec!(100.00), "USD").with_date(date(2024, 1, 1));
        let cost_new = Cost::new(dec!(200.00), "USD").with_date(date(2024, 3, 1));

        inv.add(Position::with_cost(
            Amount::new(dec!(-10), "AAPL"),
            cost_old,
        ));
        inv.add(Position::with_cost(
            Amount::new(dec!(-10), "AAPL"),
            cost_new,
        ));

        // Cover 5 shares — LIFO should pick newest short (cost 200)
        let result = inv
            .reduce(&Amount::new(dec!(5), "AAPL"), None, BookingMethod::Lifo)
            .unwrap();

        assert_eq!(result.cost_basis.unwrap().number, dec!(1000.00)); // 5 * 200
        assert_eq!(inv.units("AAPL"), dec!(-15));
    }

    // === AccountedBookingError Display tests ===
    //
    // These tests pin the canonical user-facing wording for every variant
    // of `AccountedBookingError`. The whole point of unifying booking-error
    // Display into `rustledger-core` (#750) is that there's a single source
    // of truth — and a single source of truth with no tests is one refactor
    // away from drifting again, which is exactly the failure mode that
    // produced #748. Any change to the Display strings below will break
    // these tests, forcing the author to consciously re-check pta-standards
    // conformance assertions and downstream user tooling.

    // =========================================================================
    // Regression test for issue #875 / beancount#889
    //
    // When a sell-without-cost-spec leaves a negative simple position in the
    // inventory, a subsequent augmentation WITH a cost spec should NOT be
    // misclassified as a reduction. `is_reduced_by` must only consider
    // cost-bearing positions when the incoming posting has a cost spec.
    // =========================================================================

    /// A posting with a cost spec reduces when the inventory holds the
    /// opposite sign at all, at cost or not, as beancount decides it: after
    /// `100 HOOG {1.50 EUR}` and a sale without a cost spec leaving `-25 HOOG`,
    /// `+50 HOOG {1.70 EUR}` is a reduction (it matches no lot and fails, as
    /// bean-check 3.2.3 refuses it with `No position matches`). #875 made it
    /// an augmentation; the maintainer chose beancount's answer (question 3
    /// of the semantic differential, #3071).
    #[test]
    fn a_cost_spec_reduces_against_an_opposite_uncosted_position() {
        let mut inv = Inventory::new();
        let cost = Cost::new(dec!(1.50), "EUR").with_date(date(2024, 1, 10));
        inv.add(Position::with_cost(Amount::new(dec!(100), "HOOG"), cost));
        inv.add(Position::simple(Amount::new(dec!(-25), "HOOG")));
        let spec = CostSpec::empty()
            .with_number(crate::CostNumber::PerUnit { value: dec!(1.70) })
            .with_currency("EUR");
        assert!(inv.is_booking_reduction(
            &Amount::new(dec!(50), "HOOG"),
            Some(&spec),
            BookingMethod::Strict
        ));

        // And the other direction: an uncosted long, a sale at a cost.
        let mut long = Inventory::new();
        long.add(Position::simple(Amount::new(dec!(10), "BTC")));
        let sale = CostSpec::empty()
            .with_number(crate::CostNumber::PerUnit { value: dec!(98.52) })
            .with_currency("USD");
        assert!(long.is_booking_reduction(
            &Amount::new(dec!(-1), "BTC"),
            Some(&sale),
            BookingMethod::Strict
        ));
        // NONE still never reduces.
        assert!(!long.is_booking_reduction(
            &Amount::new(dec!(-1), "BTC"),
            Some(&sale),
            BookingMethod::None
        ));
    }

    /// `is_reduced_by` itself still filters by scope when asked to.
    #[test]
    fn test_is_reduced_by_scope_filters_simple_positions() {
        let mut inv = Inventory::new();
        let cost = Cost::new(dec!(1.50), "EUR").with_date(date(2024, 1, 10));
        inv.add(Position::with_cost(Amount::new(dec!(100), "HOOG"), cost));
        inv.add(Position::simple(Amount::new(dec!(-25), "HOOG")));
        let buy_units = Amount::new(dec!(50), "HOOG");
        assert!(!inv.is_reduced_by(&buy_units, ReductionScope::CostBearingOnly));
        assert!(inv.is_reduced_by(&buy_units, ReductionScope::AllPositions));
    }

    #[test]
    fn is_booking_reduction_gates_on_method_cost_and_sign() {
        // A cost-bearing long position.
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(150), "USD").with_date(date(2024, 1, 1)),
        ));

        let sell = Amount::new(dec!(-5), "AAPL"); // opposite sign of the held lot
        let buy = Amount::new(dec!(5), "AAPL"); // same sign
        let spec = CostSpec::empty(); // only spec *presence* (is_some) matters here

        // Opposite-sign units carrying a cost spec under a lot-matching method
        // is the one combination that reduces.
        assert!(inv.is_booking_reduction(&sell, Some(&spec), BookingMethod::Strict));
        // NONE never reduces — every posting accumulates (#1182).
        assert!(!inv.is_booking_reduction(&sell, Some(&spec), BookingMethod::None));
        // No cost spec -> augmentation.
        assert!(!inv.is_booking_reduction(&sell, None, BookingMethod::Strict));
        // Same sign as the held lot -> augmentation.
        assert!(!inv.is_booking_reduction(&buy, Some(&spec), BookingMethod::Strict));
    }

    /// An inventory holding a short of 1 X at `short_cost` beside longs of
    /// 5 X at 100 USD and 5 X at `other_long` (the #2958 shape).
    fn short_beside_longs(short_cost: Number, other_long: (Number, &str)) -> Inventory {
        let mut inv = Inventory::new();
        for (units, cost, currency) in [
            (dec!(5), dec!(100), "USD"),
            (dec!(5), other_long.0, other_long.1),
            (dec!(-1), short_cost, "USD"),
        ] {
            inv.add(Position::with_cost(
                Amount::new(units, "X"),
                Cost::new(cost, currency).with_date(date(2024, 1, 5)),
            ));
        }
        inv
    }

    fn per_unit(value: Number, currency: &str) -> CostSpec {
        CostSpec::empty()
            .with_number(crate::CostNumber::PerUnit { value })
            .with_currency(currency)
    }

    /// Under AVERAGE a sale's cost is a claim about the pool's average, so a
    /// cost the pool accepts reduces it even when a lot on the sale's own side
    /// carries that cost too (#2958). Booking writes the pool's average into
    /// an AVERAGE sale it books, so this is what keeps the booked posting
    /// reading as the reduction it was.
    #[test]
    fn is_booking_reduction_average_reads_a_pool_claim_as_a_reduction_2958() {
        let inv = short_beside_longs(dec!(101), (dec!(102), "USD"));
        let sell = Amount::new(dec!(-1), "X");
        // The longs average exactly 101: the claim holds, so it sells them.
        assert!(inv.is_booking_reduction(
            &sell,
            Some(&per_unit(dec!(101), "USD")),
            BookingMethod::Average
        ));
        // Written to more places, still the pool's average.
        assert!(inv.is_booking_reduction(
            &sell,
            Some(&per_unit(dec!(101.00), "USD")),
            BookingMethod::Average
        ));
        // Lot-matching methods have no pool: 101 names the short, and the
        // sale adds to it (#2384), as before.
        for method in [
            BookingMethod::Fifo,
            BookingMethod::Lifo,
            BookingMethod::Hifo,
            BookingMethod::Strict,
        ] {
            assert!(
                !inv.is_booking_reduction(&sell, Some(&per_unit(dec!(101), "USD")), method),
                "{method:?}"
            );
        }
        // A date or label is not something the pool has: the spec stays a lot
        // filter, which is what a booked augmentation (dated by booking) is.
        let dated = per_unit(dec!(101), "USD").with_date(date(2024, 1, 6));
        assert!(!inv.is_booking_reduction(&sell, Some(&dated), BookingMethod::Average));
        let labeled = per_unit(dec!(101), "USD").with_label("lot");
        assert!(!inv.is_booking_reduction(&sell, Some(&labeled), BookingMethod::Average));
    }

    /// A cost that is not the pool's average still adds to its own side under
    /// AVERAGE (#2384), and a pool in another cost currency, or mixing two,
    /// accepts no claim (#2958).
    #[test]
    fn is_booking_reduction_average_keeps_the_own_side_exception_2958() {
        let sell = Amount::new(dec!(-1), "X");
        // The short at 105: the longs average 101, so 105 names the short.
        let inv = short_beside_longs(dec!(105), (dec!(102), "USD"));
        assert!(!inv.is_booking_reduction(
            &sell,
            Some(&per_unit(dec!(105), "USD")),
            BookingMethod::Average
        ));
        // Mixed cost currencies on the long side: no average to claim, and
        // the short at 101 USD is what 101 USD names.
        let mixed = short_beside_longs(dec!(101), (dec!(102), "EUR"));
        assert!(!mixed.is_booking_reduction(
            &sell,
            Some(&per_unit(dec!(101), "USD")),
            BookingMethod::Average
        ));
        // A pool held in another currency is not named by the claim.
        let mut eur = Inventory::new();
        for (units, cost, currency) in [(dec!(5), dec!(101), "EUR"), (dec!(-1), dec!(101), "USD")] {
            eur.add(Position::with_cost(
                Amount::new(units, "X"),
                Cost::new(cost, currency).with_date(date(2024, 1, 5)),
            ));
        }
        assert!(!eur.is_booking_reduction(
            &sell,
            Some(&per_unit(dec!(101), "USD")),
            BookingMethod::Average
        ));
    }

    /// A pool whose average does not terminate: booking writes it rounded to
    /// `Number`'s digits, and that rounded average, on a short beside the
    /// longs, must still read as naming the longs (#2958).
    #[test]
    fn is_booking_reduction_average_accepts_its_own_rounded_average_2958() {
        let mut inv = Inventory::new();
        // 1 at 100 and 2 at 101: the average is 100.666…
        for (units, cost) in [(dec!(1), dec!(100)), (dec!(2), dec!(101))] {
            inv.add(Position::with_cost(
                Amount::new(units, "X"),
                Cost::new(cost, "USD").with_date(date(2024, 1, 5)),
            ));
        }
        let rounded = dec!(302) / 3;
        assert_eq!(&rounded * Number::from(3), dec!(302));
        inv.add(Position::with_cost(
            Amount::new(dec!(-1), "X"),
            Cost::new(rounded.clone(), "USD").with_date(date(2024, 1, 5)),
        ));
        let sell = Amount::new(dec!(-1), "X");
        assert!(inv.is_booking_reduction(
            &sell,
            Some(&per_unit(rounded, "USD")),
            BookingMethod::Average
        ));
    }

    /// An account name whose `Borrow<str>` counts its calls: a `BTreeSet`
    /// query reaches a key's name only through it, so the count is how many
    /// keys a query read.
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
    struct CountedName(String);

    std::thread_local! {
        static NAMES_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    impl std::borrow::Borrow<str> for CountedName {
        fn borrow(&self) -> &str {
            NAMES_READ.with(|n| n.set(n.get() + 1));
            &self.0
        }
    }

    /// `for_each_strict_subaccount` visits exactly the strict sub-accounts,
    /// in order, on a large generated set (deep trees, Unicode segments,
    /// prefix siblings such as `Assets:A` / `Assets:AB` / `Assets:A-B`, and
    /// the same paths under several roots), and reads only a few keys per
    /// query: a filtered scan of every key, correct or not, fails the bound.
    #[test]
    fn for_each_strict_subaccount_visits_exactly_the_strict_subtree() {
        // Shrunk under Miri, whose per-step cost made the full size outrun
        // the weekly job's 40-minute budget: the oracle below filters every
        // name per query, so the test is quadratic in the set (about 1,240
        // queries over 8,655 names natively, 10.7 million prefix checks).
        // Under Miri the tree is three levels deep with full fan-out only
        // under each level's first parent: 830 names, still with every
        // segment shape and root, so a filtered scan still reads over four
        // times the 200-key bound. Every 23rd name is a query (41 in all).
        let (depth, wide, step, min_names) = if cfg!(miri) {
            (3, 1, 23, 800)
        } else {
            (4, 12, 7, 5_000)
        };
        let roots = ["Assets", "Assets2", "Assets-X", "Liabilities", "Équité"];
        let segments = [
            "A", "AB", "A-B", "A_B", "A0", "Ab", "Café", "日本", "Ünï", "Z",
        ];
        let mut names = std::collections::BTreeSet::new();
        for root in roots {
            names.insert(root.to_string());
            let mut frontier = vec![root.to_string()];
            for _depth in 0..depth {
                let mut next = Vec::new();
                for (i, parent) in frontier.iter().enumerate() {
                    // Keep the tree large but bounded: every segment under
                    // the first parents, fewer further along.
                    let take = if i < wide { segments.len() } else { 3 };
                    for segment in &segments[..take] {
                        let child = format!("{parent}:{segment}");
                        names.insert(child.clone());
                        next.push(child);
                    }
                }
                frontier = next;
            }
        }
        let index: std::collections::BTreeSet<CountedName> =
            names.iter().cloned().map(CountedName).collect();
        assert!(index.len() > min_names, "{}", index.len());

        // Every name in the set, and names that are not in it.
        let mut queries: Vec<String> = names.iter().step_by(step).cloned().collect();
        queries.extend(["Assets:A:Missing", "Assets:Ä", "Nope", "Assets:"].map(String::from));

        let mut reads = 0;
        for query in &queries {
            let prefix = format!("{query}:");
            let expected: Vec<&str> = names
                .iter()
                .filter(|n| n.starts_with(&prefix))
                .map(String::as_str)
                .collect();
            let mut visited = Vec::new();
            NAMES_READ.with(|n| n.set(0));
            for_each_strict_subaccount(&index, query, |k| visited.push(k.0.clone()));
            reads += NAMES_READ.with(std::cell::Cell::get);
            assert_eq!(visited, expected, "{query}");
        }
        // Two O(log n) searches per query; a scan reads every key per query.
        let per_query = reads / queries.len();
        assert!(
            per_query < 200,
            "{per_query} keys read per query, of {}",
            index.len()
        );
    }

    #[test]
    fn sum_account_and_subaccounts_sums_children_not_prefix_siblings() {
        let mut bank = Inventory::new();
        bank.add(Position::simple(Amount::new(dec!(10), "USD")));
        let mut checking = Inventory::new(); // sub-account: included
        checking.add(Position::simple(Amount::new(dec!(40), "USD")));
        let mut alias = Inventory::new(); // prefix sibling: excluded
        alias.add(Position::simple(Amount::new(dec!(99), "USD")));

        let mut map: FxHashMap<Account, Inventory> = FxHashMap::default();
        map.insert(Account::from("Assets:Bank"), bank);
        map.insert(Account::from("Assets:Bank:Checking"), checking);
        map.insert(Account::from("Assets:BankAlias"), alias);

        let total = sum_account_and_subaccounts(map.iter(), "Assets:Bank", &Currency::from("USD"))
            .expect("fixture fits in Number");
        assert_eq!(
            total,
            dec!(50),
            "parent (10) + sub-account (40), excluding the Assets:BankAlias prefix sibling"
        );
    }

    #[test]
    fn test_accounted_error_display_insufficient_units() {
        let err = BookingError::InsufficientUnits {
            currency: "AAPL".into(),
            requested: dec!(15),
            available: dec!(10),
        }
        .with_account("Assets:Stock".into());
        let rendered = format!("{err}");

        // Pinned by pta-standards `reduction-exceeds-inventory`
        // (`error_contains: ["not enough"]`). See #748 / #749.
        assert!(
            rendered.contains("not enough"),
            "must contain 'not enough' (pta-standards): {rendered}"
        );
        assert!(
            rendered.contains("Assets:Stock"),
            "must contain account name: {rendered}"
        );
        assert!(
            rendered.contains("15") && rendered.contains("10"),
            "must contain requested and available amounts: {rendered}"
        );
    }

    #[test]
    fn test_accounted_error_display_no_matching_lot() {
        let err = BookingError::NoMatchingLot {
            currency: "AAPL".into(),
            cost_spec: CostSpec::empty(),
        }
        .with_account("Assets:Stock".into());
        let rendered = format!("{err}");

        assert!(
            rendered.contains("No matching lot"),
            "must contain 'No matching lot': {rendered}"
        );
        assert!(
            rendered.contains("AAPL"),
            "must contain currency: {rendered}"
        );
        assert!(
            rendered.contains("Assets:Stock"),
            "must contain account name: {rendered}"
        );
    }

    #[test]
    fn test_accounted_error_display_ambiguous_match() {
        let err = BookingError::AmbiguousMatch {
            num_matches: 3,
            currency: "AAPL".into(),
        }
        .with_account("Assets:Stock".into());
        let rendered = format!("{err}");

        assert!(
            rendered.contains("Ambiguous"),
            "must contain 'Ambiguous': {rendered}"
        );
        assert!(
            rendered.contains("AAPL"),
            "must contain currency: {rendered}"
        );
        assert!(
            rendered.contains("Assets:Stock"),
            "must contain account name: {rendered}"
        );
        assert!(
            rendered.contains('3'),
            "must contain match count: {rendered}"
        );
    }

    #[test]
    fn test_accounted_error_display_currency_mismatch_renders_as_no_matching_lot() {
        // CurrencyMismatch is semantically a specialization of NoMatchingLot
        // (there is no lot for the given currency in this inventory) and the
        // canonical Display collapses them into the same user-facing phrasing
        // so that consumers filtering on E4001 don't need to special-case it.
        // This variant is defensive — no `Inventory::reduce` path currently
        // emits it — but we still pin its rendering in case a future emission
        // site is added.
        let err = BookingError::CurrencyMismatch {
            expected: "USD".into(),
            got: "EUR".into(),
        }
        .with_account("Assets:Cash".into());
        let rendered = format!("{err}");

        assert!(
            rendered.contains("No matching lot"),
            "CurrencyMismatch must render as 'No matching lot' for E4001 \
             consistency: {rendered}"
        );
        assert!(
            rendered.contains("EUR"),
            "must contain the mismatched (got) currency: {rendered}"
        );
        assert!(
            rendered.contains("Assets:Cash"),
            "must contain account name: {rendered}"
        );
    }

    /// `sign_index` must agree with a scan after EVERY mutation path, not
    /// just the ones a given test happens to follow with an
    /// `is_reduced_by` call.
    ///
    /// `is_reduced_by`'s own `debug_assert` compares the two on every call,
    /// which covers the whole suite — but only where something calls it.
    /// This walks the mutations that can move a lot between buckets and
    /// checks after each: a cost-less merge that flips a lot's sign by adding
    /// through zero, a reduction that takes a lot to exactly zero (removing
    /// it), and a partial reduction that leaves it. The comparison is
    /// explicit rather than leaning on the assertion, so it holds in release
    /// builds too.
    #[test]
    fn the_sign_index_tracks_every_mutation_path() {
        let usd = Amount::new(dec!(1), "USD");
        let aapl = Amount::new(dec!(1), "AAPL");
        let check = |inv: &Inventory, label: &str| {
            // The incrementally maintained counts must equal what a fresh
            // rebuild computes. This is the invariant that matters, and it is
            // strictly stronger than "the answers agree": an empty cache
            // still ANSWERS correctly, because `is_reduced_by` falls back to
            // the scan — so a path that quietly stopped maintaining the counts
            // would restore the O(lots) cost with every test still green.
            // Comparing against a rebuild catches that, and catches a broken
            // rebuild too, since the two are independent code.
            //
            // Zero-count entries are filtered from both sides: `units_cache`
            // keeps a currency's entry for its running total after the last
            // lot closes, which a rebuild has no reason to create.
            let counts_of = |inv: &Inventory| {
                inv.units_cache
                    .iter()
                    .filter(|(_, stats)| stats.counts != SignCounts::default())
                    .map(|(currency, stats)| (currency.as_str().to_string(), stats.counts))
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            let mut rebuilt = inv.clone();
            rebuilt.rebuild_index();
            assert_eq!(
                counts_of(inv),
                counts_of(&rebuilt),
                "the incrementally maintained sign counts diverged from a \
                 fresh rebuild after {label}",
            );
            for units in [&usd, &aapl] {
                for signed in [
                    units.clone(),
                    Amount::new(-units.number.clone(), units.currency.clone()),
                ] {
                    for scope in [
                        ReductionScope::AllPositions,
                        ReductionScope::CostBearingOnly,
                    ] {
                        assert_eq!(
                            inv.is_reduced_by(&signed, scope),
                            inv.is_reduced_by_scan(&signed, scope),
                            "the sign counts disagree with a scan after {label} \
                         for {signed:?} / {scope:?}",
                        );
                    }
                }
            }
        };

        let mut inv = Inventory::new();
        check(&inv, "empty");

        // Cost-less lot, then a merge that takes it negative through zero.
        inv.add(Position::simple(Amount::new(dec!(3), "USD")));
        check(&inv, "one simple lot");
        inv.add(Position::simple(Amount::new(dec!(-8), "USD")));
        check(&inv, "simple lot flipped negative by merge");
        inv.add(Position::simple(Amount::new(dec!(8), "USD")));
        check(&inv, "simple lot flipped back positive");

        // Cost-bearing lots, then reductions that partially and fully drain.
        let cost = Cost::new(dec!(100), "USD");
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            cost.clone(),
        ));
        check(&inv, "one cost-bearing lot");

        inv.reduce(
            &Amount::new(dec!(-4), "AAPL"),
            Some(&CostSpec::default()),
            BookingMethod::Fifo,
        )
        .expect("partial reduction");
        check(&inv, "partially reduced lot");

        inv.reduce(
            &Amount::new(dec!(-6), "AAPL"),
            Some(&CostSpec::default()),
            BookingMethod::Fifo,
        )
        .expect("full reduction");
        check(&inv, "fully drained lot");

        // STRICT with a single matching lot takes the OTHER commit path —
        // `commit_from_lot`, which maintains the caches incrementally instead
        // of rebuilding. A FIFO-only test leaves it completely uncovered.
        let mut strict = Inventory::new();
        strict.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            cost.clone(),
        ));
        check(&strict, "strict: one lot");
        strict
            .reduce(
                &Amount::new(dec!(-4), "AAPL"),
                Some(&CostSpec::default()),
                BookingMethod::Strict,
            )
            .expect("partial strict reduction");
        check(&strict, "strict: partially reduced");
        strict
            .reduce(
                &Amount::new(dec!(-6), "AAPL"),
                Some(&CostSpec::default()),
                BookingMethod::Strict,
            )
            .expect("draining strict reduction");
        check(&strict, "strict: lot drained and removed");
        assert!(
            strict.positions.is_empty(),
            "the fixture must actually remove the lot, or the removal path is \
             untested",
        );

        // A SHORT lot covered to exactly zero. A lot reaching 0 leaves its
        // bucket in the instant before it is removed (a zero lot is in none,
        // #2378), so the negative bucket must be decremented then, not after.
        // Skipping the reclassify leaves the index claiming a short lot that
        // no longer exists. (This used to be a move to the POSITIVE bucket,
        // when zero counted as positive; the hazard is the same.)
        let mut short = Inventory::new();
        short.add(Position::with_cost(
            Amount::new(dec!(-5), "AAPL"),
            Cost::new(dec!(100), "USD"),
        ));
        check(&short, "short: one negative lot");
        short
            .reduce(
                &Amount::new(dec!(5), "AAPL"),
                Some(&CostSpec::default()),
                BookingMethod::Strict,
            )
            .expect("covering the short");
        check(&short, "short: covered to zero and removed");
        assert!(
            short.positions.is_empty(),
            "the short must actually close, or the bucket flip is untested",
        );

        // And a rebuild must land on the same state as the incremental path.
        // Captured from an inventory whose last mutation was `commit_from_lot`
        // (no rebuild), so the two are genuinely independent here.
        let mut incremental_inv = Inventory::new();
        incremental_inv.add(Position::with_cost(Amount::new(dec!(10), "AAPL"), cost));
        incremental_inv
            .reduce(
                &Amount::new(dec!(-4), "AAPL"),
                Some(&CostSpec::default()),
                BookingMethod::Strict,
            )
            .expect("partial strict reduction");
        let incremental = incremental_inv.units_cache.clone();
        assert!(!incremental.is_empty(), "fixture holds a lot");
        incremental_inv.rebuild_index();
        assert_eq!(
            incremental, incremental_inv.units_cache,
            "the incrementally maintained index must equal a fresh rebuild",
        );
    }

    /// An inventory whose caches were never built still answers
    /// `is_reduced_by` correctly.
    ///
    /// The caches are `#[serde(skip)]`. Deserialization rebuilds them, but
    /// `positions_mut` hands out the position vector directly, so an
    /// inventory CAN hold lots with an empty cache. Reading the counts then
    /// would answer "not a reduction" for an inventory that plainly holds a
    /// matching lot — booking a sale as a purchase and duplicating the lot,
    /// which is the #875-class bug this predicate exists to prevent.
    ///
    /// So the unbuilt case falls back to the scan.
    ///
    /// The cache is cleared DIRECTLY here. It used to be reached through
    /// `positions_mut`, which handed out the position vector and left the
    /// caches describing the old contents — that accessor is gone, and its
    /// replacement `modify_positions` rebuilds them, so no public API produces
    /// this state any more. The fallback stays because `units_cache` is
    /// `#[serde(skip)]` and answering "not a reduction" for an inventory that
    /// plainly holds a matching lot is the unsafe direction; this constructs
    /// the state the only way left, and says so.
    #[test]
    fn an_unbuilt_cache_falls_back_to_the_scan_rather_than_answering_no() {
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(100), "USD"),
        ));
        inv.units_cache.clear();
        assert!(
            inv.units_cache.is_empty(),
            "the fixture must reach `is_reduced_by` with an unbuilt cache, or \
             it is testing the fast path instead",
        );

        assert!(
            inv.is_reduced_by(
                &Amount::new(dec!(-4), "AAPL"),
                ReductionScope::CostBearingOnly
            ),
            "a sale against a held lot must be seen as a reduction even with \
             no cache built",
        );
        assert!(
            !inv.is_reduced_by(
                &Amount::new(dec!(4), "AAPL"),
                ReductionScope::CostBearingOnly
            ),
            "a purchase in the same direction is still an augmentation",
        );

        // And once the caches are built, the answers are unchanged.
        inv.rebuild_index();
        assert!(!inv.units_cache.is_empty(), "rebuild populates the cache");
        assert!(inv.is_reduced_by(
            &Amount::new(dec!(-4), "AAPL"),
            ReductionScope::CostBearingOnly
        ));
        assert!(!inv.is_reduced_by(
            &Amount::new(dec!(4), "AAPL"),
            ReductionScope::CostBearingOnly
        ));
    }

    /// A cost-less lot sitting after a removed one keeps working.
    ///
    /// Removal used to shift every later position down one, so `simple_index`
    /// — which stores positions BY INDEX — had to be repaired to follow the
    /// shift. With tombstones nothing moves, so the entry must be left exactly
    /// where it is; repairing it now would point `add`'s merge at the wrong
    /// slot. Same test, opposite mechanism, and the consequence it guards is
    /// unchanged: a later cost-less deposit must MERGE rather than duplicate.
    ///
    /// Nothing else in the suite covers it: it needs a cost-bearing lot and a
    /// cost-less lot in the same inventory, with the cost-bearing one removed
    /// first, and inventories in most tests hold only one kind.
    #[test]
    fn removing_a_lot_repairs_the_index_of_a_later_cost_less_lot() {
        let mut inv = Inventory::new();
        // Index 0: cost-bearing. Index 1: cost-less, so `simple_index` says 1.
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(100), "USD"),
        ));
        inv.add(Position::simple(Amount::new(dec!(50), "USD")));
        assert_eq!(
            inv.units_cache
                .get(&crate::Currency::new("USD"))
                .and_then(|s| s.simple_slot),
            Some(1),
            "fixture must put the cost-less lot second, or the shift is untested",
        );

        // Drain the cost-bearing lot. STRICT takes the single-lot commit path,
        // which tombstones the slot in place.
        inv.reduce(
            &Amount::new(dec!(-10), "AAPL"),
            Some(&CostSpec::default()),
            BookingMethod::Strict,
        )
        .expect("drains the lot");

        assert_eq!(
            inv.units_cache
                .get(&crate::Currency::new("USD"))
                .and_then(|s| s.simple_slot),
            Some(1),
            "the cost-less lot did not move, so its stored slot must not change",
        );

        // The consequence a stale index actually has: this must MERGE into the
        // existing lot, not append a second one.
        inv.add(Position::simple(Amount::new(dec!(25), "USD")));
        assert_eq!(
            inv.positions().count(),
            1,
            "a stale simple_index appends a duplicate cost-less lot instead of \
             merging",
        );
        assert_eq!(inv.units("USD"), dec!(75));
    }

    /// Reducing a COST-LESS lot to zero removes it, and `simple_index` points
    /// at exactly that lot — so the entry must go, not just shift.
    #[test]
    fn removing_a_cost_less_lot_drops_its_index_entry() {
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(dec!(50), "USD")));
        assert_eq!(
            inv.units_cache
                .get(&crate::Currency::new("USD"))
                .and_then(|s| s.simple_slot),
            Some(0)
        );

        // NONE drains whatever the account holds, cost-less lots included.
        // (This used STRICT `{}`, which matched a cost-less lot until #2396
        // made a cost spec, even an empty one, match only lots held at cost.)
        inv.reduce(&Amount::new(dec!(-50), "USD"), None, BookingMethod::None)
            .expect("drains the cost-less lot");

        assert!(inv.positions().next().is_none(), "the lot is gone");
        assert_eq!(
            inv.units_cache
                .get(&crate::Currency::new("USD"))
                .and_then(|s| s.simple_slot),
            None,
            "a stale entry points at a removed lot; the next cost-less add \
             indexes past the end",
        );

        // The consequence: this must not panic and must create a fresh lot.
        inv.add(Position::simple(Amount::new(dec!(20), "USD")));
        assert_eq!(inv.units("USD"), dec!(20));
    }

    /// Every index `iter_slots` yields must address, through `Index`, the very
    /// position it was yielded with.
    ///
    /// This is trivially true while the backing store is dense — `iter_slots`
    /// is `iter().enumerate()` — and it is the whole reason that method
    /// exists. The reduction paths collect indices from it and hand them back
    /// through `Index`/`IndexMut` to mutate the lot they selected. If the
    /// store ever becomes sparse (tombstoned lots, so a cost-keyed index can
    /// survive removals) and `iter_slots` keeps counting from zero instead of
    /// reporting real slots, every reduction after the first hole mutates the
    /// WRONG LOT — silently, with correct-looking totals.
    ///
    /// So this pins the contract rather than the current implementation.
    #[test]
    fn iter_slots_yields_indices_that_address_their_own_position() {
        let mut inv = Inventory::new();
        for units in [dec!(10), dec!(20), dec!(30)] {
            inv.add(Position::with_cost(
                Amount::new(units.clone(), "AAPL"),
                Cost::new(units * dec!(10), "USD"),
            ));
        }
        // Two lots equal in UNITS and COST, which is what makes the assertion
        // below meaningful: with only distinct lots, comparing by value cannot
        // tell "the right slot" from "a slot holding an equal position".
        //
        // They carry different labels so they stay two lots. `add` merges
        // interchangeable lots now (#2118), and lots identical in every
        // recorded attribute would collapse into one, taking the duplicate
        // this test needs with them. The labels restore the shape without
        // weakening the check: the positions still compare equal on units and
        // cost, which is the trap being guarded against.
        for label in ["first", "second"] {
            inv.add(Position::with_cost(
                Amount::new(dec!(7), "AAPL"),
                Cost::new(dec!(70), "USD").with_label(label),
            ));
        }
        inv.add(Position::simple(Amount::new(dec!(99), "USD")));

        let mut seen = 0;
        for (slot, position) in inv.positions.iter_slots() {
            // Pointer identity, not `assert_eq!`. `Position: PartialEq`, so a
            // value comparison passes when a wrong index happens to land on an
            // equal lot — exactly what the duplicate pair above arranges.
            // Review catch on #2065.
            assert!(
                std::ptr::eq(std::ptr::from_ref(&inv.positions[slot]), position),
                "slot {slot} addresses a different position than the one it \
                 was yielded with",
            );
            seen += 1;
        }
        assert_eq!(
            seen,
            inv.positions().count(),
            "iter_slots must visit every live position",
        );
        assert_eq!(seen, 6, "fixture must hold six lots, two of them equal");
    }

    /// The point of tombstoning: removing a lot must not renumber the lots
    /// after it.
    ///
    /// Shifting was what made a cost-keyed match index impossible — every
    /// removal invalidated every later index. This is the property the whole
    /// sparse backing exists to provide, so it is asserted directly rather
    /// than inferred from something downstream.
    #[test]
    fn a_removal_does_not_renumber_the_lots_after_it() {
        let mut inv = Inventory::new();
        for units in [dec!(10), dec!(20), dec!(30)] {
            inv.add(Position::with_cost(
                Amount::new(units.clone(), "AAPL"),
                Cost::new(units * dec!(10), "USD"),
            ));
        }
        let before: Vec<usize> = inv.positions.iter_slots().map(|(slot, _)| slot).collect();
        assert_eq!(before, vec![0, 1, 2], "fixture must fill three slots");

        // Drain the MIDDLE lot, so a shift would move the one after it.
        inv.reduce(
            &Amount::new(dec!(-20), "AAPL"),
            Some(
                &CostSpec::empty()
                    .with_number(crate::CostNumber::PerUnit { value: dec!(200) })
                    .with_currency("USD"),
            ),
            BookingMethod::Strict,
        )
        .expect("drains the middle lot");

        let after: Vec<(usize, Number)> = inv
            .positions
            .iter_slots()
            .map(|(slot, p)| (slot, p.units.number.clone()))
            .collect();
        assert_eq!(
            after,
            vec![(0, dec!(10)), (2, dec!(30))],
            "the surviving lots must keep the slots they had; slot 1 is now a \
             tombstone and slot 2 must NOT have become slot 1",
        );
        assert_eq!(inv.positions.len(), 2, "two live lots");
        assert_eq!(inv.positions.slot_count(), 3, "three slots, one dead");
    }

    /// Tombstones must not pile up without bound.
    ///
    /// Without compaction a long-lived account accumulates one dead slot per
    /// closed lot, and every scan walks all of them — matching would degrade
    /// toward "every lot this account ever held", which is far worse than the
    /// shifting it replaced.
    ///
    /// `reduce` compacts on its own whenever no undo log is open, which is the
    /// case for every caller except a transaction in flight. This drives it
    /// exactly as the Late validator does — no engine, no explicit call —
    /// because that is the caller that would otherwise grow a dead slot per
    /// closed lot for the life of the ledger.
    #[test]
    fn tombstones_are_compacted_rather_than_accumulating() {
        let mut inv = Inventory::new();
        for i in 0..50u32 {
            let cost = Number::from(100 + i);
            inv.add(Position::with_cost(
                Amount::new(dec!(1), "AAPL"),
                Cost::new(cost.clone(), "USD"),
            ));
            inv.reduce(
                &Amount::new(dec!(-1), "AAPL"),
                Some(
                    &CostSpec::empty()
                        .with_number(crate::CostNumber::PerUnit { value: cost })
                        .with_currency("USD"),
                ),
                BookingMethod::Strict,
            )
            .expect("drains it again");
        }
        assert_eq!(inv.positions.len(), 0, "every lot was closed");
        assert!(
            inv.positions.slot_count() <= 4,
            "50 open-and-close cycles left {} slots; compaction is not running, \
             and every later scan pays for all of them",
            inv.positions.slot_count(),
        );
    }

    /// Draining a lot must take it out of the cost index.
    ///
    /// A stale entry is not merely wasteful: the slot it names is a tombstone,
    /// and it would be handed to the reduction path as a candidate. The lookup
    /// tolerates that by design, but the index still has to be maintained —
    /// otherwise the lists grow without bound as lots close, and the whole
    /// point of the index erodes. Asserted directly, because the tolerant
    /// lookup means no behavioral test can see the difference.
    /// `currencies` answers from the sign counts (#2604), and `units_cache`
    /// never forgets a currency, so a currency whose lots were all sold, or
    /// whose only lot nets to zero on the shared store, must not be listed.
    #[test]
    fn currencies_leaves_out_a_currency_with_only_empty_lots() {
        let lot = |units: Number, commodity: &str| {
            Position::with_cost(Amount::new(units, commodity), Cost::new(dec!(10), "USD"))
        };
        let mut inv = Inventory::new();
        inv.add(lot(dec!(5), "AAPL"));
        inv.add(lot(dec!(3), "MSFT"));
        inv.add(Position::simple(Amount::new(dec!(7), "EUR")));
        assert_eq!(inv.currencies(), ["AAPL", "EUR", "MSFT"]);

        inv.reduce(
            &Amount::new(dec!(-3), "MSFT"),
            Some(&CostSpec::empty()),
            BookingMethod::Fifo,
        )
        .expect("sells every MSFT");
        assert!(
            inv.units_cache.contains_key("MSFT"),
            "the cache keeps the currency"
        );
        assert_eq!(inv.currencies(), ["AAPL", "EUR"], "MSFT was sold out");

        inv.add(Position::simple(Amount::new(dec!(-7), "EUR")));
        assert_eq!(inv.currencies(), ["AAPL"], "the cost-less EUR nets to zero");

        let mut shared = Inventory::new_shared();
        shared.add(lot(dec!(2), "AAPL"));
        shared.add(lot(dec!(-2), "AAPL"));
        assert_eq!(shared.len(), 1, "the shared store keeps the zero lot");
        assert!(
            shared.currencies().is_empty(),
            "an empty lot holds no currency"
        );
        shared.add(lot(dec!(1), "MSFT"));
        assert_eq!(shared.currencies(), ["MSFT"]);
    }

    /// Draining lots removes exactly their entries from the ordered index
    /// (#2604): the removal finds the entry by binary search on the deque,
    /// whether it sits at the front (where every ordered method drains) or in
    /// the middle (a lot a sale names by its cost). After every sale
    /// the maintained index must equal one built from scratch, so a removal at
    /// the wrong position, or a stale entry left behind, fails here.
    #[test]
    fn draining_keeps_the_ordered_index_equal_to_a_fresh_build() {
        for method in [
            BookingMethod::Fifo,
            BookingMethod::Lifo,
            BookingMethod::Hifo,
        ] {
            let mut inv = Inventory::new();
            // Repeated dates and repeated costs, out of order, so the keys tie
            // and only the slot tiebreak separates entries.
            for (i, (day, cost)) in [
                (5, 7),
                (1, 9),
                (5, 3),
                (3, 9),
                (1, 7),
                (9, 1),
                (3, 5),
                (5, 9),
            ]
            .into_iter()
            .enumerate()
            {
                inv.add(Position::with_cost(
                    Amount::new(Number::from(2 + i as i64 % 3), "AAPL"),
                    Cost::new(Number::from(cost), "USD").with_date(date(2024, 1, day)),
                ));
            }
            // First a sale naming one lot by cost and date: its entry sits in
            // the middle of every ordering, which the drains below never reach.
            inv.reduce(
                &Amount::new(dec!(-2), "AAPL"),
                Some(
                    &CostSpec::empty()
                        .with_number(crate::CostNumber::PerUnit { value: dec!(9) })
                        .with_currency("USD")
                        .with_date(date(2024, 1, 3)),
                ),
                method,
            )
            .expect("sells the one lot at 9 USD on the 3rd");
            let mut sold = 1;
            let fresh_matches = |inv: &Inventory, sold: usize| {
                let maintained = inv.ordered_index.clone().expect("built by the reduction");
                let mut fresh = inv.clone();
                fresh.build_ordered_index(maintained.order);
                let fresh = fresh.ordered_index.expect("built");
                let as_vecs = |i: &OrderedIndex| {
                    let mut v: Vec<(String, Vec<usize>)> = i
                        .by_currency
                        .iter()
                        .map(|(c, slots)| (c.to_string(), slots.iter().copied().collect()))
                        .collect();
                    v.sort();
                    v
                };
                assert_eq!(
                    as_vecs(&maintained),
                    as_vecs(&fresh),
                    "{method:?}: the maintained ordered index drifted after sale {sold}",
                );
            };
            fresh_matches(&inv, sold);
            while !inv.is_empty() {
                inv.reduce(
                    &Amount::new(dec!(-3), "AAPL"),
                    Some(&CostSpec::empty()),
                    method,
                )
                .or_else(|_| {
                    // The last sale may be short; sell what is left.
                    let left = -inv.units("AAPL");
                    inv.reduce(&Amount::new(left, "AAPL"), Some(&CostSpec::empty()), method)
                })
                .expect("sells");
                sold += 1;
                fresh_matches(&inv, sold);
            }
            assert!(sold >= 6, "{method:?}: drained in {sold} sales");
        }
    }

    /// `sole_cost_currency` answers from the cost index's per-currency
    /// counts (#2604). Each step mutates the index a different way and checks
    /// the answer against the walk it replaced, so a mutation path that
    /// forgot to count is a wrong answer here (and trips the reader's own
    /// `debug_assert_eq!` against the walk).
    #[test]
    fn the_sole_cost_currency_follows_every_index_mutation() {
        let lot = |units: Number, cost: Number, currency: &str| {
            Position::with_cost(Amount::new(units, "AAPL"), Cost::new(cost, currency))
        };
        let spec = |cost: Number, currency: &str| {
            CostSpec::empty()
                .with_number(crate::CostNumber::PerUnit { value: cost })
                .with_currency(currency)
        };
        let check = |inv: &Inventory, want: Option<&str>, why: &str| {
            assert_eq!(
                inv.sole_cost_currency().as_deref(),
                want,
                "{why}: counts {:?}",
                inv.cost_index.by_cost_currency,
            );
            assert_eq!(
                inv.sole_cost_currency_scan().as_deref(),
                want,
                "{why} (walk)"
            );
        };
        // The counts themselves, exact on the owned store: an over-count
        // still answers correctly (it falls back to the walk), so only this
        // catches a removal that forgot to count, which would quietly put the
        // O(lots) walk back on every sale.
        let counted = |inv: &Inventory, want: &[(&str, u32)], why: &str| {
            let got: Vec<(String, u32)> = inv
                .cost_index
                .by_cost_currency
                .iter()
                .map(|(c, n)| (c.to_string(), *n))
                .collect();
            let want: Vec<(String, u32)> =
                want.iter().map(|(c, n)| ((*c).to_string(), *n)).collect();
            assert_eq!(got, want, "{why}: cost-currency counts");
        };

        let mut inv = Inventory::new();
        check(&inv, None, "empty");
        inv.add(Position::simple(Amount::new(dec!(5), "USD")));
        check(&inv, None, "cost-less lots have no cost currency");
        inv.add(lot(dec!(10), dec!(1), "USD"));
        check(&inv, Some("USD"), "one USD lot");
        inv.add(lot(dec!(10), dec!(2), "USD"));
        inv.add(lot(dec!(5), dec!(3), "EUR"));
        check(&inv, None, "USD and EUR lots");
        counted(&inv, &[("USD", 2), ("EUR", 1)], "USD and EUR lots");

        // A drained lot is tombstoned and leaves the index.
        inv.reduce(
            &Amount::new(dec!(-5), "AAPL"),
            Some(&spec(dec!(3), "EUR")),
            BookingMethod::Strict,
        )
        .expect("drains the EUR lot");
        check(&inv, Some("USD"), "the EUR lot was sold");
        counted(&inv, &[("USD", 2)], "the EUR lot was sold");

        // A rolled-back add rebuilds the index from the restored lots.
        inv.begin_undo();
        inv.add(lot(dec!(1), dec!(4), "EUR"));
        check(&inv, None, "an EUR lot inside the undo log");
        inv.rollback_undo();
        check(&inv, Some("USD"), "rolled back");
        counted(&inv, &[("USD", 2)], "rolled back");

        // FIFO drains through the multi-lot commit; compaction rebuilds.
        inv.reduce(
            &Amount::new(dec!(-15), "AAPL"),
            Some(&CostSpec::empty()),
            BookingMethod::Fifo,
        )
        .expect("drains one lot and part of the next");
        inv.compact_if_sparse();
        check(&inv, Some("USD"), "after a FIFO drain and compaction");
        counted(&inv, &[("USD", 1)], "after a FIFO drain and compaction");
        inv.reduce(
            &Amount::new(dec!(-5), "AAPL"),
            Some(&CostSpec::empty()),
            BookingMethod::Fifo,
        )
        .expect("drains the rest");
        check(&inv, None, "every cost lot sold");
        counted(&inv, &[], "every cost lot sold");

        // A round trip rebuilds the caches.
        inv.add(lot(dec!(2), dec!(7), "CHF"));
        let back: Inventory =
            serde_json::from_str(&serde_json::to_string(&inv).expect("serializes"))
                .expect("deserializes");
        check(&back, Some("CHF"), "after a round trip");

        // The shared store keeps a lot netted to zero, and its index slot:
        // the counts then name a currency only an EMPTY lot is held in.
        let mut shared = Inventory::new_shared();
        shared.add(lot(dec!(1), dec!(5), "EUR"));
        shared.add(lot(dec!(-1), dec!(5), "EUR"));
        check(&shared, None, "only an empty EUR lot");
        shared.add(lot(dec!(3), dec!(6), "USD"));
        check(&shared, Some("USD"), "a USD lot beside an empty EUR lot");
    }

    #[test]
    fn draining_a_lot_removes_it_from_the_cost_index() {
        let spec = || {
            CostSpec::empty()
                .with_number(crate::CostNumber::PerUnit { value: dec!(100) })
                .with_currency("USD")
        };
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "AAPL"),
            Cost::new(dec!(100), "USD"),
        ));
        assert_eq!(inv.cost_index.len(), 1, "the lot is indexed");

        inv.reduce(
            &Amount::new(dec!(-10), "AAPL"),
            Some(&spec()),
            BookingMethod::Strict,
        )
        .expect("drains the lot");

        assert!(
            inv.cost_index.is_empty(),
            "the drained lot is still indexed: {:?}",
            inv.cost_index,
        );

        // And the same cost can be re-used afterwards without tripping over
        // the old slot — the case a stale entry would reach.
        inv.add(Position::with_cost(
            Amount::new(dec!(5), "AAPL"),
            Cost::new(dec!(100), "USD"),
        ));
        let result = inv
            .reduce(
                &Amount::new(dec!(-5), "AAPL"),
                Some(&spec()),
                BookingMethod::Strict,
            )
            .expect("re-buying at the same cost and selling must work");
        assert_eq!(result.matched.len(), 1);
        assert_eq!(inv.positions.len(), 0);
    }

    /// `modify_positions` hands over a DENSE vector and rebuilds every cache.
    ///
    /// It replaced `positions_mut`, which returned the backing vector
    /// directly. Two promises to keep: the closure must never see tombstones
    /// (the sparse backing is an implementation detail), and everything
    /// derived — units totals, the cost-less merge index, the cost index and
    /// the sign counts — must describe what the closure left, not what was
    /// there before. The old accessor kept none of that, which its own docs
    /// warned about.
    #[test]
    fn modify_positions_hands_over_a_dense_vector_and_rebuilds_the_caches() {
        let mut inv = Inventory::new();
        for units in [dec!(10), dec!(20)] {
            inv.add(Position::with_cost(
                Amount::new(units.clone(), "AAPL"),
                Cost::new(units * dec!(10), "USD"),
            ));
        }
        // Drain the first lot so a tombstone exists before the handover.
        inv.reduce(
            &Amount::new(dec!(-10), "AAPL"),
            Some(
                &CostSpec::empty()
                    .with_number(crate::CostNumber::PerUnit { value: dec!(100) })
                    .with_currency("USD"),
            ),
            BookingMethod::Strict,
        )
        .expect("drains the first lot");
        assert_eq!(inv.positions.slot_count(), 2, "one live lot, one tombstone");

        inv.modify_positions(|positions| {
            assert_eq!(
                positions.len(),
                1,
                "the closure must see only live lots; tombstones are ours, not \
                 the caller's",
            );
            positions.push(Position::simple(Amount::new(dec!(5), "USD")));
        });

        // Every derived structure now describes what the closure left.
        assert_eq!(inv.units("USD"), dec!(5), "units_cache rebuilt");
        assert_eq!(inv.units("AAPL"), dec!(20));
        assert_eq!(inv.positions.len(), 2);

        // simple_index rebuilt: a further cost-less add MERGES.
        inv.add(Position::simple(Amount::new(dec!(2), "USD")));
        assert_eq!(inv.positions.len(), 2, "merged rather than appended");
        assert_eq!(inv.units("USD"), dec!(7));

        // cost_index rebuilt: the surviving lot is still findable by its cost.
        inv.reduce(
            &Amount::new(dec!(-20), "AAPL"),
            Some(
                &CostSpec::empty()
                    .with_number(crate::CostNumber::PerUnit { value: dec!(200) })
                    .with_currency("USD"),
            ),
            BookingMethod::Strict,
        )
        .expect("the surviving lot is still reachable through the cost index");
        assert_eq!(inv.units("AAPL"), dec!(0));
    }

    /// A detached snapshot carries no lot index and never grows a partial
    /// one (#2383).
    ///
    /// It holds its lots with an empty `cost_index`. If `add` then indexed
    /// only the new lot, a reduction naming an OLD lot's cost would find a
    /// non-empty index without it, trust it, and report no matching lot.
    #[test]
    fn a_detached_snapshot_stays_complete_when_changed() {
        let d = date(2024, 1, 1);
        let lot = |n: Number, cost: Number| {
            Position::with_cost(Amount::new(n, "AAPL"), Cost::new(cost, "USD").with_date(d))
        };
        let mut booking = Inventory::new();
        for cost in [dec!(100), dec!(110), dec!(120)] {
            booking.add(lot(dec!(10), cost));
        }
        booking
            .reduce(
                &Amount::new(dec!(-10), "AAPL"),
                Some(
                    &CostSpec::empty()
                        .with_number(crate::CostNumber::PerUnit { value: dec!(110) })
                        .with_currency("USD"),
                ),
                BookingMethod::Strict,
            )
            .expect("drains the 110 lot");

        let mut snap = booking.detached_snapshot();
        assert_eq!(snap, booking, "same positions");
        assert_eq!(snap.units("AAPL"), dec!(20));
        assert!(snap.cost_index.is_empty(), "no lot index is copied");
        assert!(matches!(snap.positions, PositionStore::Owned(_)));

        // Same identity merges, as on any inventory; a new one is added.
        snap.add(lot(dec!(5), dec!(100)));
        snap.add(lot(dec!(1), dec!(130)));
        assert_eq!(snap.len(), 3, "the 100 lot merged, the 130 lot was added");
        assert!(
            snap.cost_index.is_empty(),
            "add must not start a partial index"
        );
        assert_eq!(snap.units("AAPL"), dec!(26));

        // The reduction a partial index would get wrong: an OLD lot, by cost,
        // on a clone (which must inherit the flag).
        let mut clone = snap.clone();
        clone
            .reduce(
                &Amount::new(dec!(-10), "AAPL"),
                Some(
                    &CostSpec::empty()
                        .with_number(crate::CostNumber::PerUnit { value: dec!(120) })
                        .with_currency("USD"),
                ),
                BookingMethod::Strict,
            )
            .expect("the 120 lot is still found");
        assert_eq!(clone.units("AAPL"), dec!(16));
    }

    /// A shared snapshot's cost index clones in O(1), and is complete.
    ///
    /// `Inventory` derives `Clone`, and BQL clones a shared running balance
    /// ONCE PER OUTPUT ROW — the executor says so directly above the call.
    /// The shared backing makes the positions O(1) to clone, which is what
    /// #1086 needed; a plain map holding an entry per distinct cost put O(lots)
    /// straight back into every one of those clones: 8,000 lots took 7.6 GB
    /// (#2388).
    ///
    /// This used to be `a_shared_snapshot_carries_no_cost_index`, which called
    /// `rebuild_index` before asserting the index was empty. The rebuild was
    /// the one path that skipped the shared store; `add`, the path BQL takes,
    /// indexed every lot, so the test passed while every row copied the map.
    /// Each step below is asserted after `add` alone, and again after a
    /// rebuild.
    ///
    /// Nothing else in the suite would notice: the index is invisible in
    /// results, and no instruction profile here runs BQL. So the clone is
    /// asserted directly, on the representation.
    #[test]
    fn a_shared_snapshot_clones_its_cost_index_in_constant_time() {
        let lot = |units: Number| {
            Position::with_cost(
                Amount::new(units.clone(), "AAPL"),
                Cost::new(units * dec!(10), "USD"),
            )
        };
        let shares_its_index =
            |a: &Inventory, b: &Inventory| match (&a.cost_index.map, &b.cost_index.map) {
                (CostMap::Shared(x), CostMap::Shared(y)) => x.ptr_eq(y),
                _ => false,
            };

        let mut shared = Inventory::new_shared();
        for units in [dec!(10), dec!(20), dec!(30)] {
            shared.add(lot(units));
        }
        // After `add` alone: the path BQL's running balance takes.
        assert_eq!(shared.cost_index.len(), 3, "every lot is indexed");
        let row = shared.clone();
        assert!(
            shares_its_index(&shared, &row),
            "cloning a shared snapshot copied its cost index; every per-row \
             clone pays O(lots) for it (#2388): {:?}",
            shared.cost_index,
        );

        // A rebuild keeps it persistent AND complete. It used to leave the
        // map empty, after which `add` indexed only the lots that came later:
        // the lots from before stopped merging.
        shared.rebuild_index();
        assert_eq!(shared.cost_index.len(), 3, "the rebuild indexes every lot");
        assert!(shares_its_index(&shared, &shared.clone()));
        shared.add(lot(dec!(10)));
        assert_eq!(
            shared.len(),
            3,
            "a lot added after a rebuild must merge into the one it matches",
        );
        assert_eq!(shared.units("AAPL"), dec!(70));
        // The row taken before is untouched by the later add.
        assert_eq!(row.units("AAPL"), dec!(60));
        assert_eq!(row.len(), 3);

        // The owned backing — the one that books — keeps the plain map.
        let mut owned = Inventory::new();
        for units in [dec!(10), dec!(20), dec!(30)] {
            owned.add(lot(units));
        }
        assert!(matches!(owned.cost_index.map, CostMap::Owned(_)));
        assert_eq!(owned.cost_index.len(), 3);

        // And a snapshot still books CORRECTLY: a reduction converts it to
        // the owned store, the index with it, and finds the lot by its cost.
        let result = shared
            .reduce(
                &Amount::new(dec!(-20), "AAPL"),
                Some(
                    &CostSpec::empty()
                        .with_number(crate::CostNumber::PerUnit { value: dec!(200) })
                        .with_currency("USD"),
                ),
                BookingMethod::Strict,
            )
            .expect("a shared snapshot finds the lot it holds");
        assert_eq!(result.matched.len(), 1);
        assert!(matches!(shared.cost_index.map, CostMap::Owned(_)));
        assert_eq!(row.units("AAPL"), dec!(60), "the earlier row is untouched");
    }

    /// Tombstones must not reach the wire, and a round trip must come back
    /// dense.
    ///
    /// Every other round-trip test builds its inventory with `add` alone, so
    /// none of them has a tombstone in it — the sparse backing was entirely
    /// untested through serde. It matters twice over: the wire format is
    /// pinned by downstream snapshots, and a leaked `null` would both break
    /// them and deserialize into a lot that does not exist.
    #[test]
    fn a_drained_lot_does_not_reach_the_wire() {
        let mut inv = Inventory::new();
        for units in [dec!(10), dec!(20)] {
            inv.add(Position::with_cost(
                Amount::new(units.clone(), "AAPL"),
                Cost::new(units * dec!(10), "USD"),
            ));
        }
        inv.reduce(
            &Amount::new(dec!(-10), "AAPL"),
            Some(
                &CostSpec::empty()
                    .with_number(crate::CostNumber::PerUnit { value: dec!(100) })
                    .with_currency("USD"),
            ),
            BookingMethod::Strict,
        )
        .expect("drains the first lot");
        assert_eq!(
            inv.positions.slot_count(),
            2,
            "the fixture must actually hold a tombstone, or this proves nothing",
        );
        assert_eq!(inv.positions.len(), 1, "one live lot");

        let json = serde_json::to_string(&inv).expect("serializes");
        // Check the positions ARRAY, not the whole string: `Cost`'s optional
        // `date` and `label` serialize as `null` legitimately, so a bare
        // "contains null" search reports a leak that is not there.
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        let wire_positions = parsed
            .get("positions")
            .and_then(serde_json::Value::as_array)
            .expect("positions is an array");
        assert_eq!(
            wire_positions.len(),
            1,
            "the wire must carry only the live lot, not the tombstone: {json}",
        );
        assert!(
            !wire_positions.iter().any(serde_json::Value::is_null),
            "a tombstone leaked onto the wire as a null element: {json}",
        );

        let round_tripped: Inventory = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(
            round_tripped.positions.slot_count(),
            1,
            "the round trip must come back dense, not carrying the hole",
        );
        assert_eq!(round_tripped.positions.len(), 1);
        assert_eq!(round_tripped.units("AAPL"), dec!(20));
        assert_eq!(
            round_tripped
                .positions()
                .next()
                .expect("one lot")
                .units
                .number,
            dec!(20),
        );

        // The rebuilt caches must work: the surviving lot is still bookable.
        let mut round_tripped = round_tripped;
        round_tripped
            .reduce(
                &Amount::new(dec!(-20), "AAPL"),
                Some(
                    &CostSpec::empty()
                        .with_number(crate::CostNumber::PerUnit { value: dec!(200) })
                        .with_currency("USD"),
                ),
                BookingMethod::Strict,
            )
            .expect("the deserialized lot is reachable");
        assert_eq!(round_tripped.units("AAPL"), dec!(0));
    }
}

#[cfg(test)]
mod scratch_tests {
    //! The scratch session (`begin_scratch` / `end_scratch`) and the AVERAGE
    //! plan/commit split. In debug builds `end_scratch` also compares every
    //! field, derived caches included, against a copy taken at the start, and
    //! `commit_average` compares its cost index against a rebuilt one, so each
    //! test here exercises those witnesses too.
    use super::{BookingMethod, Inventory};
    use crate::{Amount, Cost, CostSpec, NaiveDate, Position};
    use rustledger_core::Number;
    use rustledger_core::dec;

    fn day(d: u8) -> NaiveDate {
        crate::naive_date(2024, 1, u32::from(d)).expect("valid date")
    }

    fn lot(units: Number, currency: &str, cost: Number, d: u8) -> Position {
        Position::with_cost(
            Amount::new(units, currency),
            Cost::new(cost, "USD").with_date(day(d)),
        )
    }

    /// An account holding lots of three commodities at assorted costs, as an
    /// investment account does, with a few already drained (tombstones).
    fn account() -> Inventory {
        let mut inv = Inventory::new();
        for d in 1..=12u8 {
            for (i, currency) in ["AAA", "BBB", "CCC"].into_iter().enumerate() {
                let cost = Number::from(100 + u32::from(d) * 3 + u32::try_from(i).expect("small"));
                inv.add(lot(dec!(10.0), currency, cost, d));
            }
        }
        inv.reduce(
            &Amount::new(dec!(-10), "BBB"),
            Some(&spec(dec!(104), 1)),
            BookingMethod::Strict,
        )
        .expect("drains a lot");
        inv
    }

    fn spec(cost: Number, d: u8) -> CostSpec {
        CostSpec::empty()
            .with_number(crate::CostNumber::PerUnit { value: cost })
            .with_currency("USD")
            .with_date(day(d))
    }

    /// What every later observer sees: the positions, scale included, and the
    /// running total per currency.
    fn observed(inv: &Inventory) -> String {
        let totals: Vec<String> = ["AAA", "BBB", "CCC"]
            .iter()
            .map(|c| inv.units(c).to_string())
            .collect();
        format!("{:?} {totals:?}", inv.positions().collect::<Vec<_>>())
    }

    /// The same reductions on the restored inventory and on an untouched copy
    /// give the same results, so the restored one also BEHAVES as before.
    fn assert_behaves_like(restored: &mut Inventory, copy: &mut Inventory, method: BookingMethod) {
        for (units, currency, spec) in [
            (dec!(-15), "AAA", None),
            (dec!(-10), "CCC", Some(spec(dec!(108), 2))),
            (dec!(-3), "BBB", None),
        ] {
            let spec = spec.unwrap_or_else(CostSpec::empty);
            let a = restored.reduce(&Amount::new(units.clone(), currency), Some(&spec), method);
            let b = copy.reduce(&Amount::new(units, currency), Some(&spec), method);
            assert_eq!(format!("{a:?}"), format!("{b:?}"));
        }
        assert_eq!(observed(restored), observed(copy));
    }

    #[test]
    fn test_end_scratch_undoes_strict_reductions_exactly() {
        let mut inv = account();
        let mut copy = inv.clone();
        let before = observed(&inv);
        assert!(inv.begin_scratch());
        // A sale naming three lots, the first two drained, the third partly:
        // what a STRICT ledger writes for a sale spanning lots.
        for (units, cost, d) in [
            (dec!(-10), dec!(103), 1),
            (dec!(-10), dec!(106), 2),
            (dec!(-4), dec!(109), 3),
        ] {
            inv.reduce(
                &Amount::new(units, "AAA"),
                Some(&spec(cost, d)),
                BookingMethod::Strict,
            )
            .expect("names a lot");
        }
        // And a failed one, which must not disturb the undo either.
        assert!(
            inv.reduce(
                &Amount::new(dec!(-1), "AAA"),
                Some(&spec(dec!(103), 1)),
                BookingMethod::Strict
            )
            .is_err()
        );
        assert_ne!(observed(&inv), before, "the session reduced the account");
        inv.end_scratch();
        assert_eq!(observed(&inv), before);
        assert_behaves_like(&mut inv, &mut copy, BookingMethod::Strict);
    }

    #[test]
    fn test_end_scratch_undoes_ordered_reductions_and_adds() {
        let mut inv = account();
        // Builds the ordered index, which the session must then restore.
        inv.reduce(
            &Amount::new(dec!(-1), "CCC"),
            Some(&CostSpec::empty()),
            BookingMethod::Fifo,
        )
        .expect("fifo sale");
        let mut copy = inv.clone();
        let before = observed(&inv);
        assert!(inv.begin_scratch());
        inv.reduce(
            &Amount::new(dec!(-25), "AAA"),
            Some(&CostSpec::empty()),
            BookingMethod::Fifo,
        )
        .expect("fifo sale");
        inv.add(lot(dec!(7), "AAA", dec!(1), 30));
        inv.add(lot(dec!(7), "DDD", dec!(2), 31));
        inv.reduce(
            &Amount::new(dec!(-9), "CCC"),
            Some(&CostSpec::empty()),
            BookingMethod::Lifo,
        )
        .expect("lifo sale rebuilds the index in another order");
        inv.end_scratch();
        assert_eq!(observed(&inv), before);
        assert_eq!(inv.units("DDD"), Number::ZERO);
        assert_behaves_like(&mut inv, &mut copy, BookingMethod::Fifo);
    }

    #[test]
    fn test_end_scratch_undoes_an_average_reduction() {
        let mut inv = account();
        let mut copy = inv.clone();
        let before = observed(&inv);
        assert!(inv.begin_scratch());
        inv.reduce(
            &Amount::new(dec!(-33), "BBB"),
            Some(&CostSpec::empty()),
            BookingMethod::Average,
        )
        .expect("average sale");
        inv.reduce(
            &Amount::new(dec!(-5), "BBB"),
            Some(&CostSpec::empty()),
            BookingMethod::Average,
        )
        .expect("a second sale from the merged pool");
        inv.end_scratch();
        assert_eq!(observed(&inv), before);
        assert_behaves_like(&mut inv, &mut copy, BookingMethod::Average);
    }

    #[test]
    fn test_begin_scratch_refuses_inside_an_undo_log_or_a_session() {
        let mut inv = account();
        assert!(inv.begin_scratch());
        assert!(!inv.begin_scratch(), "one session at a time");
        inv.end_scratch();
        inv.end_scratch(); // a no-op with none open
        inv.begin_undo();
        assert!(
            !inv.begin_scratch(),
            "an open undo log owns the backing's log"
        );
        inv.commit_undo();
        assert!(inv.begin_scratch());
        inv.end_scratch();
    }

    /// The lots a session drained can be named again once it ends: a STRICT
    /// sale finds its lot through the cost index, so the index's buckets must
    /// come back with the lots. Release builds have no witness comparing the
    /// index itself, so this asks the question booking asks next.
    #[test]
    fn test_end_scratch_restores_the_cost_index_of_the_lots_it_drained() {
        let mut inv = account();
        let mut copy = inv.clone();
        assert!(inv.begin_scratch());
        for (units, cost, d) in [(dec!(-10), dec!(103), 1), (dec!(-4), dec!(106), 2)] {
            inv.reduce(
                &Amount::new(units, "AAA"),
                Some(&spec(cost, d)),
                BookingMethod::Strict,
            )
            .expect("names a lot");
        }
        inv.end_scratch();
        for (units, cost, d) in [(dec!(-10), dec!(103), 1), (dec!(-10), dec!(106), 2)] {
            let units = Amount::new(units, "AAA");
            let spec = spec(cost, d);
            let restored = inv.reduce(&units, Some(&spec), BookingMethod::Strict);
            assert!(restored.is_ok(), "{restored:?}");
            let untouched = copy.reduce(&units, Some(&spec), BookingMethod::Strict);
            assert_eq!(format!("{restored:?}"), format!("{untouched:?}"));
        }
        assert_eq!(observed(&inv), observed(&copy));
    }

    /// A session that empties most of an account does not compact it: the
    /// compaction would renumber the slots the session's log refers to, and
    /// `end_scratch` would put lots back in the wrong places. Two of three
    /// lots drained leave more dead slots than live ones, which outside a
    /// session compacts on the next reduction.
    #[test]
    fn test_end_scratch_restores_an_account_its_session_mostly_emptied() {
        let mut inv = Inventory::new();
        for (cost, d) in [(dec!(10), 1), (dec!(20), 2), (dec!(30), 3)] {
            inv.add(lot(dec!(1), "AAA", cost, d));
        }
        let mut copy = inv.clone();
        let before = observed(&inv);
        assert!(inv.begin_scratch());
        for (cost, d) in [(dec!(10), 1), (dec!(20), 2), (dec!(30), 3)] {
            inv.reduce(
                &Amount::new(dec!(-1), "AAA"),
                Some(&spec(cost, d)),
                BookingMethod::Strict,
            )
            .expect("names a lot");
        }
        inv.end_scratch();
        assert_eq!(observed(&inv), before);
        for (cost, d) in [(dec!(30), 3), (dec!(10), 1), (dec!(20), 2)] {
            let units = Amount::new(dec!(-1), "AAA");
            let spec = spec(cost, d);
            let restored = inv.reduce(&units, Some(&spec), BookingMethod::Strict);
            let untouched = copy.reduce(&units, Some(&spec), BookingMethod::Strict);
            assert!(restored.is_ok(), "{restored:?}");
            assert_eq!(format!("{restored:?}"), format!("{untouched:?}"));
        }
    }

    /// The AVERAGE preview (`try_reduce`, from `&self`) answers what the
    /// reduction does, and the reduction's incremental commit leaves the
    /// account as a full rebuild would.
    #[test]
    fn test_average_preview_and_commit_match_the_reduction() {
        let mut inv = Inventory::new();
        for (units, cost) in [
            (dec!(10), dec!(100)),
            (dec!(3), dec!(101.5)),
            (dec!(7), dec!(99.25)),
        ] {
            inv.add(Position::with_cost(
                Amount::new(units, "X"),
                Cost::new(cost, "USD"),
            ));
        }
        inv.add(Position::simple(Amount::new(dec!(5.000), "USD")));
        for sale in [dec!(-4), dec!(-6.5), dec!(-1), dec!(-8.5)] {
            let units = Amount::new(sale, "X");
            let spec = CostSpec::empty();
            let preview = inv.try_reduce(&units, Some(&spec), BookingMethod::Average);
            let done = inv.reduce(&units, Some(&spec), BookingMethod::Average);
            assert_eq!(format!("{preview:?}"), format!("{done:?}"));
            let mut rebuilt = inv.clone();
            rebuilt.rebuild_index();
            assert_eq!(observed(&inv), observed(&rebuilt));
            assert_eq!(inv.units("X").to_string(), rebuilt.units("X").to_string());
            assert_eq!(
                inv.units("USD").to_string(),
                rebuilt.units("USD").to_string()
            );
        }
        assert!(inv.units("X").is_zero(), "the pool is sold out");
        // A refused spec is refused by the preview as by the reduction.
        let dated = CostSpec::empty().with_date(day(1));
        let units = Amount::new(dec!(-1), "X");
        assert_eq!(
            format!(
                "{:?}",
                inv.try_reduce(&units, Some(&dated), BookingMethod::Average)
            ),
            format!(
                "{:?}",
                inv.clone()
                    .reduce(&units, Some(&dated), BookingMethod::Average)
            ),
        );
    }
}
