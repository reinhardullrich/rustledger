//! Cost and cost specification types.
//!
//! A [`Cost`] represents the acquisition cost of a position (lot). It includes
//! the per-unit cost, currency, optional acquisition date, and optional label.
//!
//! A [`CostSpec`] is used for matching against existing costs or specifying
//! new costs when all fields may not be known.

// rkyv's enum derive (used on `CostNumber` below) synthesizes a
// per-variant `Archived*` struct whose generated `pub value` field
// doesn't inherit the source variant's field doc. Item-level
// `#[allow(missing_docs)]` doesn't propagate into the macro-emitted
// sibling items, so the suppression must live at module scope.
// Limited to the `rkyv` feature so hand-written items still get the
// lint under non-rkyv builds; reviewers should check that any new
// rkyv-archived type added to this file has docs on its source fields
// (review A-3.2).
#![cfg_attr(feature = "rkyv", allow(missing_docs))]

use crate::NaiveDate;
use rustledger_core::Number;
use serde::{Deserialize, Serialize};
use std::fmt;

use crate::Amount;

#[cfg(feature = "rkyv")]
use crate::intern::{AsNaiveDate, AsNumber};

/// A cost represents the acquisition cost of a position (lot).
///
/// When you buy 10 shares of AAPL at $150 on 2024-01-15, the cost is:
/// - number: 150
/// - currency: "USD"
/// - date: Some(2024-01-15)
/// - label: None (or Some("lot1") if labeled)
///
/// # Examples
///
/// ```
/// use rustledger_core::Cost;
/// use rustledger_core::dec;
///
/// let cost = Cost::new(dec!(150.00), "USD")
///     .with_date(rustledger_core::naive_date(2024, 1, 15).unwrap());
///
/// assert_eq!(cost.number, dec!(150.00));
/// assert_eq!(cost.currency, "USD");
/// assert!(cost.date.is_some());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "rkyv",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub struct Cost {
    /// Cost per unit
    #[cfg_attr(feature = "rkyv", rkyv(with = AsNumber))]
    pub number: Number,
    /// Currency of the cost
    pub currency: crate::Currency,
    /// Acquisition date (optional, for lot identification)
    #[cfg_attr(feature = "rkyv", rkyv(with = rkyv::with::Map<AsNaiveDate>))]
    pub date: Option<NaiveDate>,
    /// Lot label (optional, for explicit lot identification)
    pub label: Option<String>,
    /// Independent acquisition identity, including through transfers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Box<crate::LotOrigin>>,
}

impl Cost {
    /// Create a new cost with the given number and currency.
    ///
    /// Create a new cost with exact precision.
    /// Use this for user-specified values that should preserve their precision.
    #[must_use]
    pub fn new(number: Number, currency: impl Into<crate::Currency>) -> Self {
        Self {
            number,
            currency: currency.into(),
            date: None,
            label: None,
            origin: None,
        }
    }

    /// Add a date to this cost.
    #[must_use]
    pub const fn with_date(mut self, date: NaiveDate) -> Self {
        self.date = Some(date);
        self
    }

    /// Add an optional date to this cost.
    #[must_use]
    pub const fn with_date_opt(mut self, date: Option<NaiveDate>) -> Self {
        self.date = date;
        self
    }

    /// Add a label to this cost.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Add an optional label to this cost.
    #[must_use]
    pub fn with_label_opt(mut self, label: Option<String>) -> Self {
        self.label = label;
        self
    }

    /// Get the cost as an amount.
    #[must_use]
    pub fn as_amount(&self) -> Amount {
        Amount::new(self.number.clone(), self.currency.clone())
    }

    /// Calculate the total cost for a given number of units.
    #[must_use]
    pub fn total_cost(&self, units: Number) -> Amount {
        Amount::new(units * &self.number, self.currency.clone())
    }
}

impl fmt::Display for Cost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Match Beancount's `Position.__str__` format: `{ 520 USD}` —
        // single space after the opening brace, no space before the
        // closing brace. The space matters for BQL-output compat: the
        // compat harness diffs row-by-row against bean-query, and the
        // pre-fix `{520 USD}` form accounted for ~137 of 510 file ×
        // query mismatches. Verified against beanquery 0.2.0 + beancount
        // 3.2.3 (matches what CI installs and what the dev shell now
        // ships via the compat container — see PR #1047). Source-level
        // `format_cost_spec` (used by `rledger format` to round-trip
        // ledger files) keeps the no-space `{N CCY}` form because that
        // matches Beancount's `print` command output, not its
        // `Position.__str__`.
        write!(f, "{{ {} {}", self.number, self.currency)?;
        if let Some(date) = self.date {
            write!(f, ", {date}")?;
        }
        if let Some(label) = &self.label {
            // Escape via `format::escape_string` so labels containing
            // `"`, `\`, or `\n` round-trip safely. Without this a label
            // like `say "hi"` would render as `"say "hi""` — a parse
            // error if anyone tried to feed it back to a Beancount-
            // compatible reader.
            write!(f, ", \"{}\"", crate::format::escape_string(label))?;
        }
        write!(f, "}}")
    }
}

/// A cost specification for matching or creating costs.
///
/// Unlike [`Cost`], all fields are optional to allow partial matching.
/// This is used in postings where the user may specify only some
/// cost components (e.g., just the date to match a specific lot).
///
/// # Matching Rules
///
/// A `CostSpec` matches a `Cost` if all specified fields match:
/// - If `number` is `Some`, it must equal the cost's number
/// - If `currency` is `Some`, it must equal the cost's currency
/// - If `date` is `Some`, it must equal the cost's date
/// - If `label` is `Some`, it must equal the cost's label
///
/// # Examples
///
/// ```
/// use rustledger_core::{Cost, CostSpec};
/// use rustledger_core::dec;
///
/// let cost = Cost::new(dec!(150.00), "USD")
///     .with_date(rustledger_core::naive_date(2024, 1, 15).unwrap());
///
/// // Match by date only
/// let spec = CostSpec::default().with_date(rustledger_core::naive_date(2024, 1, 15).unwrap());
/// assert!(spec.matches(&cost));
///
/// // Match by wrong date
/// let spec2 = CostSpec::default().with_date(rustledger_core::naive_date(2024, 1, 16).unwrap());
/// assert!(!spec2.matches(&cost));
/// ```
/// The numeric component of a [`CostSpec`].
///
/// Beancount cost specs name a number in one of two source-level
/// shapes:
///
/// - `{150.00 USD}` — per-unit cost ([`Self::PerUnit`])
/// - `{{ 1500.00 USD }}` — total cost for the posting's units
///   ([`Self::Total`])
///
/// Booking keeps the source total and its exact per-unit equivalent in
/// [`Self::PerUnitFromTotal`] so exports can preserve the original notation.
///
/// A cost spec without a number at all (e.g. `{}` for a booking-
/// deferred lot match) is represented by `CostSpec.number: None`.
///
/// Pre-#1164 the per-unit and total numbers were two independent
/// `Option<Number>` fields on `CostSpec`. The invalid both-set state
/// was prevented only by parser discipline and downstream defensive
/// branches; the "booked from total" state was modeled accidentally
/// by setting both fields, with the meaning encoded only in code
/// comments. Folding the axes into one enum makes both the
/// pre-booking invalid state unrepresentable AND the post-booking
/// derived state explicit.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "rkyv",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
// Serde uses the `kind`-tagged internal representation so this enum
// matches the wire shape used by FFI-WASI, WASM, Python compat, and
// plugin-types. Pre-tag, serde defaulted to the external-tag form
// (`{"PerUnit": "100"}`) which diverged from those boundaries —
// downstream clients had to know which surface they were talking to.
// (Module-level `allow(missing_docs)` at the top of this file
// silences the rkyv-generated archived-struct field doc warnings —
// see the file header comment.)
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CostNumber {
    /// Per-unit cost as written: `{150.00 USD}`. Booking leaves this
    /// shape unchanged.
    PerUnit {
        /// Per-unit value.
        #[cfg_attr(feature = "rkyv", rkyv(with = AsNumber))]
        value: Number,
    },
    /// Total cost as written: `{{ 1500.00 USD }}`. Booking rewrites
    /// this to [`Self::PerUnitFromTotal`] once units are known.
    Total {
        /// Total value.
        #[cfg_attr(feature = "rkyv", rkyv(with = AsNumber))]
        value: Number,
    },
    /// Post-booking state: a per-unit value derived from a
    /// `{{ total USD }}` spec at booking time, with the source total
    /// preserved for exact residual math. Pre-#1164 this was modeled
    /// implicitly by setting both `number_per` and `number_total` on
    /// `CostSpec`. The payload is a separate [`BookedCost`] struct
    /// so the booking-time invariant lives on a named type with
    /// constructor methods that enforce it.
    PerUnitFromTotal(BookedCost),
    /// Compound cost as written: `{5.00 # 10.00 USD}` — per-unit AND a
    /// lump total on top (beancount's `compound_amount`). On N units the
    /// cost totals `N * per_unit + total`; booking rewrites this to
    /// [`Self::PerUnitFromTotal`] with that combined total once units
    /// are known. `{# 10.00 USD}` parses as `per_unit = 0` and `{5.00 #
    /// USD}` as `total = 0` — arithmetically exact in both cases.
    ///
    /// Before #1700 the parser folded this form into [`Self::Total`]
    /// with only the post-`#` value, silently misweighing every
    /// compound spec (valid ledgers errored, invalid ones passed).
    Compound {
        /// Per-unit component (`a` in `{a # b}`); zero when omitted.
        #[cfg_attr(feature = "rkyv", rkyv(with = AsNumber))]
        per_unit: Number,
        /// Lump total component (`b` in `{a # b}`); zero when omitted.
        #[cfg_attr(feature = "rkyv", rkyv(with = AsNumber))]
        total: Number,
    },
}

/// Payload of [`CostNumber::PerUnitFromTotal`].
///
/// The original total must equal the per-unit value times the absolute quantity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "rkyv",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub struct BookedCost {
    /// Per-unit cost, derived as `total / |units|` during booking.
    /// Used by lot tracking, display (Python-compat post-booking
    /// per-unit form), and validation reads that want a per-unit
    /// value.
    #[cfg_attr(feature = "rkyv", rkyv(with = AsNumber))]
    pub per_unit: Number,
    /// Original total as written.
    #[cfg_attr(feature = "rkyv", rkyv(with = AsNumber))]
    pub total: Number,
}

/// Diagnostic for a failed [`BookedCost`] consistency check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookedCostInvariantError {
    /// The per-unit value the caller supplied.
    pub per_unit: Number,
    /// The total value the caller supplied.
    pub total: Number,
    /// The units value the caller supplied (caller-side sign retained
    /// so error messages can show what came in).
    pub units: Number,
    /// `per_unit * |units|`, the value we'd expect `total` to equal.
    pub derived_total: Number,
    /// `|derived_total - total|`, the magnitude of the violation.
    pub abs_diff: Number,
}

impl fmt::Display for BookedCostInvariantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.units.is_zero() {
            return write!(
                f,
                "BookedCost requires non-zero units, got per_unit ({}), total ({}), units (0)",
                self.per_unit, self.total
            );
        }
        write!(
            f,
            "BookedCost invariant violated: per_unit ({}) * |units| ({}) = {} ≠ total ({}), absolute difference {}",
            self.per_unit,
            self.units.abs(),
            self.derived_total,
            self.total,
            self.abs_diff
        )
    }
}

impl std::error::Error for BookedCostInvariantError {}

impl BookedCost {
    fn check_invariant(
        per_unit: Number,
        total: Number,
        units: Number,
    ) -> Result<(), BookedCostInvariantError> {
        let derived_total = &per_unit * units.abs();
        if !units.is_zero() && derived_total == total {
            return Ok(());
        }
        let abs_diff = (&derived_total - &total).abs();
        Err(BookedCostInvariantError {
            per_unit,
            total,
            units,
            derived_total,
            abs_diff,
        })
    }
    /// Construct a cost from an exact quotient and its total.
    /// Panics if the units are zero or the product differs from the total.
    #[must_use]
    pub fn new(per_unit: Number, total: Number, units: Number) -> Self {
        Self::try_new(per_unit, total, units).unwrap_or_else(|e| panic!("{e}"))
    }

    /// Check a supplied cost at an input boundary.
    /// # Errors
    /// Zero units or an inconsistent product.
    pub fn try_new(
        per_unit: Number,
        total: Number,
        units: Number,
    ) -> Result<Self, BookedCostInvariantError> {
        Self::check_invariant(per_unit.clone(), total.clone(), units)?;
        Ok(Self { per_unit, total })
    }
    /// Construct from rkyv archive bytes the host itself wrote.
    ///
    /// Bypasses the consistency invariant because rkyv archives carry
    /// no units at the deserialization site, and the host invariant
    /// was already enforced when the bytes were written. **Do not
    /// call from boundary code** — every FFI / plugin / parser
    /// ingress must go through [`Self::try_new`] (which surfaces a
    /// typed error) so inconsistent pairs cannot enter the host.
    ///
    /// The name reflects the trust assumption: the caller has
    /// verified (via cache-version checks, archive integrity, etc.)
    /// that the bytes were produced by this host's own booker.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_archive_bytes_trusted(per_unit: Number, total: Number) -> Self {
        Self { per_unit, total }
    }

    /// Construct an *intentionally inconsistent* `BookedCost` for
    /// fuzzing trust-boundary code that must reject such inputs.
    ///
    /// Separate from [`Self::from_archive_bytes_trusted`] so the
    /// "trusted" name doesn't lie at fuzz call sites — the fuzzer
    /// explicitly generates pathological inputs. Gated behind the
    /// `fuzz` Cargo feature so normal builds can't reach it (review
    /// A-4.4); fuzz targets and integration tests that want to
    /// stress trust-boundary code in convert bridges must opt in via
    /// `features = ["fuzz"]` on their `rustledger-core` dep.
    #[cfg(any(feature = "fuzz", test))]
    #[doc(hidden)]
    #[must_use]
    pub const fn from_fuzz_unchecked(per_unit: Number, total: Number) -> Self {
        Self { per_unit, total }
    }
}

impl CostNumber {
    /// Exact cost per unit for a compound cost. Zero units have no unit cost.
    #[must_use]
    pub fn compound_per_unit(per_unit: Number, total: Number, units: Number) -> Option<Number> {
        Some(per_unit + total.checked_div(units.abs())?)
    }

    /// Return the per-unit value if this number carries one.
    ///
    /// - [`Self::PerUnit`] → `Some(its Number)`
    /// - [`Self::PerUnitFromTotal`] → `Some(per_unit)`
    /// - [`Self::Total`] → `None` (booking hasn't computed per-unit yet)
    #[must_use]
    pub fn per_unit(&self) -> Option<Number> {
        self.per_unit_ref().cloned()
    }

    fn per_unit_ref(&self) -> Option<&Number> {
        match self {
            Self::PerUnit { value } => Some(value),
            Self::PerUnitFromTotal(b) => Some(&b.per_unit),
            // The effective per-unit is (N*per_unit + total)/N — unknown
            // until units are, same as Total.
            Self::Total { .. } | Self::Compound { .. } => None,
        }
    }

    /// Return the total value if this number carries one.
    ///
    /// - [`Self::Total`] → `Some(its Number)`
    /// - [`Self::PerUnitFromTotal`] → `Some(total)`
    /// - [`Self::PerUnit`] → `None`
    #[must_use]
    pub fn total(&self) -> Option<Number> {
        match self {
            Self::Total { value } => Some(value.clone()),
            Self::PerUnitFromTotal(b) => Some(b.total.clone()),
            // Compound's `total` field is only the lump component; the
            // whole total (N*per_unit + total) needs units. Exposing the
            // lump here would misweigh callers that treat this as the
            // full total — the exact bug class this variant fixes.
            Self::PerUnit { .. } | Self::Compound { .. } => None,
        }
    }

    /// The total cost of `units` under this cost number, exhaustive over
    /// every variant — stored totals are preferred for precision, exactly
    /// like the `total()`-then-`per_unit()` chain, but `Compound` is
    /// handled instead of silently dropped:
    ///
    /// - `Total` / `PerUnitFromTotal`: the stored total (precision-exact),
    ///   with the sign following `units`.
    /// - `PerUnit`: `value * units` (sign carries through `units`).
    /// - `Compound { per_unit, total }`: `per_unit * units + total × sign(units)`
    ///   (the `N·a + b` rule from #1704; `total` is only the lump).
    ///
    /// Stored totals and lumps are written as positive magnitudes in
    /// source, so the sign is taken from `units` for EVERY variant — a
    /// reduction (negative units) yields a negative total across the
    /// board, the same sign rule the balance-weight ladder applies.
    /// (Pre-fix, `Total`/`PerUnitFromTotal` returned the unsigned stored
    /// total while `PerUnit` was signed through multiplication, so
    /// reductions costed with opposite signs depending on the spec shape.)
    ///
    /// Consumers computing "what did N units cost" MUST use this rather
    /// than chaining the `total()`/`per_unit()` accessors — both return
    /// `None` for `Compound`, and accessor-chain fallbacks silently
    /// miscost compound lots (the doctor/clamp bug class).
    #[must_use]
    pub fn total_for(&self, units: Number) -> Number {
        match self {
            Self::Total { value } => value * units.signum(),
            Self::PerUnitFromTotal(b) => &b.total * units.signum(),
            Self::PerUnit { value } => value * units,
            Self::Compound { per_unit, total } => per_unit * &units + total * units.signum(),
        }
    }
}

/// A cost specification on a posting (`{...}` or `{{...}}`).
///
/// Carries the parsed cost-spec axes: the numeric component (per-unit
/// vs total, modeled as the mutually-exclusive [`CostNumber`] enum),
/// currency, lot date, label, and merge flag. Any subset may be
/// missing — `{}` corresponds to all-fields-`None` plus `merge: false`,
/// which lets the booker do lot matching deferred to inventory.
///
/// Pre-#1164 this struct had two independent `Option<Number>` fields
/// (`number_per`, `number_total`). The mutual-exclusion invariant was
/// enforced only by parser discipline; the post-booking "derived per-
/// unit from total" state was modeled accidentally by setting both
/// fields at once. The new shape (`number: Option<CostNumber>`) makes
/// the invalid state unrepresentable and the derived state explicit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(
    feature = "rkyv",
    derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)
)]
pub struct CostSpec {
    /// The numeric component: per-unit, total, or absent.
    ///
    /// Replaces the pre-#1164 `number_per` / `number_total` pair, which
    /// allowed the invalid both-set state at the type level. See
    /// [`CostNumber`] for the per-unit vs total distinction.
    pub number: Option<CostNumber>,
    /// Currency of the cost (if specified)
    pub currency: Option<crate::Currency>,
    /// Acquisition date (if specified)
    #[cfg_attr(feature = "rkyv", rkyv(with = rkyv::with::Map<AsNaiveDate>))]
    pub date: Option<NaiveDate>,
    /// Lot label (if specified)
    pub label: Option<String>,
    /// Independent acquisition identity, including through transfers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Box<crate::LotOrigin>>,
    /// Whether to merge with existing lot (average cost)
    pub merge: bool,
}

/// True only if this lot exactly accounts for the written total.
#[must_use]
pub fn matches_stated_total(per_unit: Number, units: Number, total: Number) -> bool {
    per_unit * units.abs() == total
}

impl CostSpec {
    /// Create an empty cost spec.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Set the cost number directly.
    ///
    /// The mutual exclusion between per-unit and total is enforced by
    /// the [`CostNumber`] enum — there is no way to set both. Callers
    /// construct the variant explicitly:
    ///
    /// ```ignore
    /// CostSpec::empty().with_number(CostNumber::PerUnit { value: dec!(150) });
    /// CostSpec::empty().with_number(CostNumber::Total { value: dec!(1500) });
    /// ```
    ///
    /// Pre-#1164 this slot was a pair of `Option<Number>` fields;
    /// pre-this-PR there were `with_per_unit` / `with_total`
    /// convenience shims that perpetuated the two-axis mental model
    /// in caller code and silently overwrote each other if both were
    /// called. Both are gone — there's exactly one way to set a cost
    /// number now.
    #[must_use]
    pub fn with_number(mut self, number: CostNumber) -> Self {
        self.number = Some(number);
        self
    }

    /// Set the currency.
    #[must_use]
    pub fn with_currency(mut self, currency: impl Into<crate::Currency>) -> Self {
        self.currency = Some(currency.into());
        self
    }

    /// Set the date.
    #[must_use]
    pub const fn with_date(mut self, date: NaiveDate) -> Self {
        self.date = Some(date);
        self
    }

    /// Set the label.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Set the merge flag (for average cost booking).
    #[must_use]
    pub const fn with_merge(mut self) -> Self {
        self.merge = true;
        self
    }

    /// Check if this is an empty cost spec (all fields None).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.number.is_none()
            && self.currency.is_none()
            && self.date.is_none()
            && self.label.is_none()
            && self.origin.is_none()
            && !self.merge
    }

    /// Check if this cost spec matches a cost.
    ///
    /// All specified fields must match the corresponding cost fields.
    /// Per-unit matching uses `CostNumber::per_unit()` — a `Total`-only
    /// spec doesn't constrain the per-unit lot value (booking hasn't
    /// resolved it yet), but a `PerUnitFromTotal` post-booking spec
    /// does.
    #[must_use]
    pub fn matches(&self, cost: &Cost) -> bool {
        // Check per-unit cost — constrains the lot whenever the spec
        // carries a per-unit value (PerUnit or PerUnitFromTotal).
        if let Some(n) = self.number.as_ref().and_then(CostNumber::per_unit_ref)
            && n != &cost.number
        {
            return false;
        }
        // Check currency
        if let Some(c) = &self.currency
            && c != &cost.currency
        {
            return false;
        }
        // Check date
        if let Some(d) = &self.date
            && cost.date.as_ref() != Some(d)
        {
            return false;
        }
        if self.origin.is_some() && self.origin != cost.origin {
            return false;
        }
        // Check label
        if let Some(l) = &self.label
            && cost.label.as_ref() != Some(l)
        {
            return false;
        }
        true
    }

    /// Resolve this cost spec to a concrete cost, given the number of units.
    ///
    /// If the number is `CostNumber::Total`, the per-unit cost is
    /// calculated as `total / |units|`. Full precision is preserved to
    /// avoid cost basis errors when the position is later sold.
    /// `PerUnitFromTotal` already carries the derived per-unit value
    /// from a prior booking pass — using `b.per_unit` directly is
    /// equivalent to recomputing `b.total / |units|` because
    /// [`BookedCost::new`] enforces that invariant at construction.
    ///
    /// Returns `None` if required fields (currency, number) are missing.
    #[must_use]
    pub fn resolve(&self, units: Number, date: NaiveDate) -> Option<Cost> {
        let currency = self.currency.clone()?;
        let number = match self.number.clone()? {
            // User-specified per-unit cost.
            CostNumber::PerUnit { value: per } => per,
            CostNumber::Total { value: total } => total.checked_div(units.abs())?,
            CostNumber::Compound { per_unit, total } => {
                CostNumber::compound_per_unit(per_unit, total, units)?
            }
            // Already booked: `b.per_unit == b.total / |units|` by
            // `BookedCost::new`'s invariant, so this is identical to
            // the `Total` arm above but without the redivision.
            CostNumber::PerUnitFromTotal(b) => b.per_unit,
        };

        Some(Cost {
            origin: self.origin.clone(),
            number,
            currency,
            date: if matches!(self.origin.as_deref(), Some(crate::LotOrigin::Pooled)) {
                None
            } else {
                self.date.or(Some(date))
            },
            label: self.label.clone(),
        })
    }
}

impl fmt::Display for CostSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{{")?;
        // Max 5 elements: number, currency, date, label, merge
        let mut parts = Vec::with_capacity(5);

        match self.number.clone() {
            Some(CostNumber::PerUnit { value: n }) => parts.push(format!("{n}")),
            Some(CostNumber::PerUnitFromTotal(b)) => parts.push(format!("{}", b.per_unit)),
            Some(CostNumber::Total { value: n }) => parts.push(format!("# {n}")),
            Some(CostNumber::Compound { per_unit, total }) => {
                parts.push(format!("{per_unit} # {total}"));
            }
            None => {}
        }
        if let Some(c) = &self.currency {
            parts.push(c.to_string());
        }
        if let Some(d) = self.date {
            parts.push(d.to_string());
        }
        if let Some(l) = &self.label {
            parts.push(format!("\"{l}\""));
        }
        if self.merge {
            parts.push("*".to_string());
        }

        write!(f, "{}", parts.join(", "))?;
        write!(f, "}}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `compound_per_unit` had no test in this crate at all: its only coverage
    // was in `rustledger-booking`, which `cargo mutants --package
    // rustledger-core` never runs, so replacing the whole body with `None` or
    // `Some(0)` survived the mutation gate (#2365).

    #[test]
    fn compound_per_unit_is_per_unit_plus_total_over_units() {
        // {10 # 5} over 2 units: 10 + 5/2.
        let got = CostNumber::compound_per_unit(Number::from(10), Number::from(5), Number::from(2));
        assert_eq!(got, Some(Number::new(125, 1)));
    }

    #[test]
    fn compound_per_unit_takes_the_magnitude_of_the_units() {
        // A reduction arrives with negative units; the per-unit cost does not flip.
        let got =
            CostNumber::compound_per_unit(Number::from(10), Number::from(5), Number::from(-2));
        assert_eq!(got, Some(Number::new(125, 1)));
    }

    #[test]
    fn compound_per_unit_of_a_small_lot_is_not_zero() {
        // #2351: `(N*a + b) / N` rounded `N*a` to zero for a small lot. The
        // `a + b/N` form keeps the per-unit exactly.
        let per_unit = Number::new(1, 18);
        let got = CostNumber::compound_per_unit(per_unit.clone(), Number::ZERO, Number::new(1, 11));
        assert_eq!(got, Some(per_unit));
    }

    #[test]
    fn compound_per_unit_is_undefined_for_zero_units() {
        let got = CostNumber::compound_per_unit(Number::from(10), Number::from(5), Number::ZERO);
        assert_eq!(got, None);
    }

    #[test]
    fn compound_per_unit_reports_an_addition_past_the_ceiling() {
        // #2327: the quotient fits but the sum does not.
        let got = CostNumber::compound_per_unit(Number::MAX, Number::from(1), Number::from(1));
        assert_eq!(got, Some(Number::MAX + 1));
    }
    use rustledger_core::dec;

    /// `total_for` must be exhaustive: every variant yields the correct
    /// total for N units, including `Compound` (which the `total()` /
    /// `per_unit()` accessors both refuse — the doctor/clamp bug class).
    #[test]
    fn total_for_covers_all_variants() {
        let n = Number::from(10);
        assert_eq!(
            CostNumber::PerUnit {
                value: Number::new(500, 2)
            }
            .total_for(n.clone()),
            Number::new(5000, 2), // 10 * 5.00
        );
        assert_eq!(
            CostNumber::Total {
                value: Number::new(6000, 2)
            }
            .total_for(n.clone()),
            Number::new(6000, 2), // stored total, precision-exact
        );
        let booked = BookedCost::new(Number::new(600, 2), Number::new(6000, 2), n.clone());
        assert_eq!(
            CostNumber::PerUnitFromTotal(booked).total_for(n.clone()),
            Number::new(6000, 2), // stored total preferred
        );
        assert_eq!(
            CostNumber::Compound {
                per_unit: Number::new(500, 2),
                total: Number::new(1000, 2),
            }
            .total_for(n),
            Number::new(6000, 2), // 10*5.00 + 10.00 = N*a + b
        );
    }

    #[test]
    fn total_for_signs_reductions_consistently() {
        // Stored totals/lumps are positive magnitudes in source; the sign
        // must come from `units` for EVERY variant, or reductions cost
        // with opposite signs depending on spec shape (review catch on
        // the original fix: Total/PerUnitFromTotal were unsigned while
        // PerUnit signed through multiplication).
        let n = Number::from(-10);
        assert_eq!(
            CostNumber::PerUnit {
                value: Number::new(500, 2)
            }
            .total_for(n.clone()),
            Number::new(-5000, 2),
        );
        assert_eq!(
            CostNumber::Total {
                value: Number::new(6000, 2)
            }
            .total_for(n.clone()),
            Number::new(-6000, 2),
        );
        let booked = BookedCost::new(Number::new(600, 2), Number::new(6000, 2), n.abs());
        assert_eq!(
            CostNumber::PerUnitFromTotal(booked).total_for(n.clone()),
            Number::new(-6000, 2),
        );
        assert_eq!(
            CostNumber::Compound {
                per_unit: Number::new(500, 2),
                total: Number::new(1000, 2),
            }
            .total_for(n),
            Number::new(-6000, 2), // -10*5.00 + 10.00*sign(-10)
        );
        // Zero units: everything costs zero.
        assert_eq!(
            CostNumber::Total {
                value: Number::new(6000, 2)
            }
            .total_for(Number::ZERO),
            Number::ZERO,
        );
    }

    /// Large products promote without losing the exact total.
    #[test]
    fn total_for_reports_a_total_past_the_range() {
        let units = Number::from(10_000_000_000_000_000_i64);
        let per_unit = CostNumber::PerUnit {
            value: Number::from(10_000_000_000_000_i64),
        };
        assert_eq!(
            per_unit.total_for(units.clone()),
            Number::from(10_i128.pow(29))
        );
        assert_eq!(
            per_unit.total_for(units).to_string(),
            "100000000000000000000000000000"
        );
        let compound = CostNumber::Compound {
            per_unit: Number::MAX,
            total: Number::from(1),
        };
        assert_eq!(
            compound.total_for(Number::from(1)),
            Number::MAX + Number::from(1)
        );
        assert_eq!(compound.total_for(Number::from(-1)), {
            -Number::MAX - Number::from(1)
        });
    }

    /// Products beyond compact precision retain every digit.
    #[test]
    fn total_for_reports_a_total_it_would_round() {
        let tiny = CostNumber::PerUnit {
            value: dec!(0.000000000000001),
        };
        assert_eq!(tiny.total_for(dec!(0.000000000000001)), Number::new(1, 30));
        assert_eq!(
            tiny.total_for(dec!(0.000000000000001)),
            dec!(0.000000000000001) * dec!(0.000000000000001)
        );
        let digits = CostNumber::PerUnit {
            value: dec!(1.23456789012345678901234567),
        };
        assert_eq!(
            digits.total_for(dec!(0.005)),
            "0.00617283945061728394506172835".parse::<Number>().unwrap()
        );
        // Inside the mantissa it is the exact product, scale and all.
        assert_eq!(
            digits.total_for(dec!(2)).to_string(),
            "2.46913578024691357802469134"
        );
    }

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        crate::naive_date(year, month, day).unwrap()
    }

    #[test]
    fn test_cost_new() {
        let cost = Cost::new(dec!(150.00), "USD");
        assert_eq!(cost.number, dec!(150.00));
        assert_eq!(cost.currency, "USD");
        assert!(cost.date.is_none());
        assert!(cost.label.is_none());
    }

    #[test]
    fn test_cost_builder() {
        let cost = Cost::new(dec!(150.00), "USD")
            .with_date(date(2024, 1, 15))
            .with_label("lot1");

        assert_eq!(cost.date, Some(date(2024, 1, 15)));
        assert_eq!(cost.label, Some("lot1".to_string()));
    }

    #[test]
    fn test_cost_total() {
        let cost = Cost::new(dec!(150.00), "USD");
        let total = cost.total_cost(dec!(10));
        assert_eq!(total.number, dec!(1500.00));
        assert_eq!(total.currency, "USD");
    }

    #[test]
    fn test_resolve_total_cost_zero_units_returns_none() {
        // `0 X {{100 USD}}`: a Total cost over zero units. Before the guard,
        // `total / units.abs()` was `100 / 0`, which PANICKED in `validate`/`pad`
        // (which call `resolve`). It must now resolve to `None` (uncosted).
        let spec = CostSpec::empty()
            .with_number(CostNumber::Total {
                value: dec!(100.00),
            })
            .with_currency("USD");
        assert_eq!(spec.resolve(Number::ZERO, date(2024, 1, 15)), None);
        // Non-zero units still resolve to the per-unit cost.
        let cost = spec.resolve(dec!(4), date(2024, 1, 15)).unwrap();
        assert_eq!(cost.number, dec!(25)); // 100 / 4
    }

    #[test]
    fn test_cost_display() {
        let cost = Cost::new(dec!(150.00), "USD")
            .with_date(date(2024, 1, 15))
            .with_label("lot1");
        let s = format!("{cost}");
        assert!(s.contains("150.00"));
        assert!(s.contains("USD"));
        assert!(s.contains("2024-01-15"));
        assert!(s.contains("lot1"));
    }

    /// Exact-format regression covering both fixes in this PR:
    /// - leading space inside `{` (matches Beancount Position.__str__)
    /// - special-character escaping in labels via `format::escape_string`
    #[test]
    fn test_cost_display_escapes_special_characters_in_label() {
        // Bare per-unit cost — pin the leading-space form.
        let bare = Cost::new(dec!(520), "USD");
        assert_eq!(format!("{bare}"), "{ 520 USD}");

        // With date.
        let dated = Cost::new(dec!(520.00), "USD").with_date(date(2024, 1, 15));
        assert_eq!(format!("{dated}"), "{ 520.00 USD, 2024-01-15}");

        // Embedded double-quote.
        let quoted = Cost::new(dec!(100.00), "USD")
            .with_date(date(2024, 1, 15))
            .with_label("say \"hi\"");
        assert_eq!(
            format!("{quoted}"),
            "{ 100.00 USD, 2024-01-15, \"say \\\"hi\\\"\"}"
        );

        // Embedded backslash.
        let backslash = Cost::new(dec!(50.00), "USD").with_label("path\\to\\lot");
        assert_eq!(
            format!("{backslash}"),
            "{ 50.00 USD, \"path\\\\to\\\\lot\"}"
        );

        // Embedded newline.
        let newline = Cost::new(dec!(75.00), "USD").with_label("line1\nline2");
        assert_eq!(format!("{newline}"), "{ 75.00 USD, \"line1\\nline2\"}");

        // Plain label still works (no escaping changes for safe chars).
        let plain = Cost::new(dec!(540.00), "USD")
            .with_date(date(2024, 2, 15))
            .with_label("lot-A");
        assert_eq!(format!("{plain}"), "{ 540.00 USD, 2024-02-15, \"lot-A\"}");
    }

    #[test]
    fn test_cost_spec_empty() {
        let mut spec = CostSpec::empty();
        assert!(spec.is_empty());
        spec.origin = Some(Box::new(crate::LotOrigin::Pooled));
        assert!(!spec.is_empty());
    }

    #[test]
    fn test_cost_spec_matches() {
        let cost = Cost::new(dec!(150.00), "USD")
            .with_date(date(2024, 1, 15))
            .with_label("lot1");

        // Empty spec matches everything
        assert!(CostSpec::empty().matches(&cost));

        // Match by number
        let spec = CostSpec::empty().with_number(crate::CostNumber::PerUnit {
            value: dec!(150.00),
        });
        assert!(spec.matches(&cost));

        // Wrong number
        let spec = CostSpec::empty().with_number(crate::CostNumber::PerUnit {
            value: dec!(160.00),
        });
        assert!(!spec.matches(&cost));

        // Match by currency
        let spec = CostSpec::empty().with_currency("USD");
        assert!(spec.matches(&cost));

        // Match by date
        let spec = CostSpec::empty().with_date(date(2024, 1, 15));
        assert!(spec.matches(&cost));

        // Match by label
        let spec = CostSpec::empty().with_label("lot1");
        assert!(spec.matches(&cost));

        // Match by all
        let spec = CostSpec::empty()
            .with_number(crate::CostNumber::PerUnit {
                value: dec!(150.00),
            })
            .with_currency("USD")
            .with_date(date(2024, 1, 15))
            .with_label("lot1");
        assert!(spec.matches(&cost));
    }

    #[test]
    fn test_cost_spec_resolve() {
        let spec = CostSpec::empty()
            .with_number(crate::CostNumber::PerUnit {
                value: dec!(150.00),
            })
            .with_currency("USD");

        let cost = spec.resolve(dec!(10), date(2024, 1, 15)).unwrap();
        assert_eq!(cost.number, dec!(150.00));
        assert_eq!(cost.currency, "USD");
        assert_eq!(cost.date, Some(date(2024, 1, 15)));
    }

    #[test]
    fn test_cost_spec_resolve_total() {
        let spec = CostSpec::empty()
            .with_number(crate::CostNumber::Total {
                value: dec!(1500.00),
            })
            .with_currency("USD");

        let cost = spec.resolve(dec!(10), date(2024, 1, 15)).unwrap();
        assert_eq!(cost.number, dec!(150.00)); // 1500 / 10
        assert_eq!(cost.currency, "USD");
    }

    // ===== BookedCost / PerUnitFromTotal tests (#1164) =====

    #[test]
    fn booked_cost_new_accepts_consistent_pair() {
        // 10 units of "300 total" → 30 per-unit. Constructor must
        // accept; debug_assert sees per_unit * |units| == total.
        let b = BookedCost::new(dec!(30), dec!(300), dec!(10));
        assert_eq!(b.per_unit, dec!(30));
        assert_eq!(b.total, dec!(300));
    }

    #[test]
    fn booked_cost_new_accepts_negative_units() {
        // Sales (negative units) still produce consistent
        // PerUnitFromTotal: per_unit * |units| == total uses .abs().
        let b = BookedCost::new(dec!(30), dec!(300), dec!(-10));
        assert_eq!(b.per_unit, dec!(30));
    }

    #[test]
    #[should_panic(expected = "BookedCost invariant violated")]
    fn booked_cost_new_rejects_inconsistent_pair_in_debug() {
        // per_unit (50) * |units| (10) = 500, NOT 300. Invariant must
        // fire. Release builds would skip the check by design — this
        // test verifies the debug-build safety net.
        let _ = BookedCost::new(dec!(50), dec!(300), dec!(10));
    }

    #[test]
    #[should_panic(expected = "requires non-zero units")]
    fn booked_cost_new_rejects_zero_units_in_debug() {
        // Post-A-3.5/B-3.1: zero units is structurally meaningless
        // for the post-booking shape (every per_unit "works" by
        // zero-multiplication). `new` debug-asserts and panics;
        // `try_new` returns a typed error. The booker never
        // constructs PerUnitFromTotal with zero units (see book.rs),
        // so this only fires when boundary code forgets to validate.
        let _ = BookedCost::new(dec!(7), dec!(99), dec!(0));
    }

    #[test]
    fn booked_cost_from_archive_bytes_trusted_skips_invariant() {
        // rkyv deserialization uses this when units aren't at hand.
        // Constructs the inconsistent pair without panicking —
        // verifying it's truly unchecked. Plugin / FFI ingress code
        // must NOT use this path; they get `try_new`.
        let b = BookedCost::from_archive_bytes_trusted(dec!(50), dec!(300));
        assert_eq!(b.per_unit, dec!(50));
        assert_eq!(b.total, dec!(300));
    }

    #[test]
    fn booked_cost_from_fuzz_unchecked_skips_invariant() {
        // Fuzz harness uses this to generate pathological inputs that
        // stress trust-boundary code in convert bridges. Distinct
        // from the archive constructor at the source level so grep
        // can identify each kind of bypass.
        let b = BookedCost::from_fuzz_unchecked(dec!(999999), dec!(0.01));
        assert_eq!(b.per_unit, dec!(999999));
        assert_eq!(b.total, dec!(0.01));
    }

    #[test]
    fn booked_cost_try_new_rejects_inconsistent_pair_with_diagnostic() {
        // Trust-boundary constructor must return a typed error for
        // inconsistent pairs. 10 units × 50/u = 500, not 999.
        let err = BookedCost::try_new(dec!(50), dec!(999), dec!(10))
            .expect_err("expected invariant error for inconsistent input");
        assert_eq!(err.per_unit, dec!(50));
        assert_eq!(err.total, dec!(999));
        assert_eq!(err.units, dec!(10));
        assert_eq!(err.derived_total, dec!(500));
        assert_eq!(err.abs_diff, dec!(499));

        // Display includes both supplied and derived values for
        // plugin-author diagnostics.
        let msg = format!("{err}");
        assert!(msg.contains("50") && msg.contains("999") && msg.contains("500"));
    }

    #[test]
    fn booked_cost_try_new_rejects_zero_units() {
        // Pre-fix the zero-units case short-circuited to "valid",
        // defeating the trust-boundary guard at every input bridge
        // (review B-3.1). PerUnitFromTotal is structurally
        // meaningless for zero units — every per_unit "works" by
        // zero-multiplication. Reject explicitly with `tolerance:
        // None` so callers can distinguish this from a numeric
        // mismatch.
        let err = BookedCost::try_new(dec!(999999), dec!(0.01), dec!(0))
            .expect_err("zero units must be rejected, not silently accepted");
        assert!(format!("{err}").contains("non-zero units"));
    }

    #[test]
    fn booked_cost_try_new_accepts_consistent_pair() {
        let result = BookedCost::try_new(dec!(50), dec!(500), dec!(10));
        assert!(result.is_ok());
    }

    #[test]
    #[should_panic(expected = "BookedCost invariant violated")]
    fn booked_cost_panics_in_debug_on_inconsistent_wide_amount() {
        let huge = Number::from_str_exact("5000000000000000").unwrap();
        let _ = BookedCost::new(huge.clone(), Number::from_str_exact("0.01").unwrap(), huge);
    }

    #[test]
    fn booked_cost_reports_an_exact_wide_difference() {
        let big = Number::from_str_exact("50000000000000000000000000000").unwrap();
        let err = BookedCost::try_new(-big.clone(), big, Number::ONE)
            .expect_err("opposite signs must disagree");
        assert_eq!(err.abs_diff, Number::from(10_i128.pow(29)));
    }

    #[test]
    fn booked_cost_reports_an_exact_wide_product() {
        let per_unit = Number::from_str_exact("5000000000000000").unwrap();
        let units = Number::from_str_exact("5000000000000000").unwrap();
        let total = Number::from_str_exact("0.01").unwrap();
        let err = BookedCost::try_new(per_unit, total, units)
            .expect_err("the supplied total differs from the exact product");
        assert_eq!(err.derived_total, Number::from(25 * 10_i128.pow(30)));
        assert_eq!(err.abs_diff, err.derived_total - dec!(0.01));
    }

    #[test]
    fn booked_cost_preserves_a_recurring_quotient() {
        let total = dec!(300);
        let units = dec!(1.763);
        let per_unit = total.clone() / units.clone();
        // This must NOT panic.
        let _ = BookedCost::new(per_unit, total, units);
    }
    #[test]
    fn stated_totals_match_only_exact_products() {
        let third = dec!(100) / 3;
        assert!(matches_stated_total(third.clone(), dec!(-3), dec!(100.00)));
        assert!(!matches_stated_total(third, dec!(-1), dec!(33.33)));
        for wrong in [
            dec!(99.99),
            dec!(100.01),
            dec!(100.000000000000000000000000001),
        ] {
            assert!(!matches_stated_total(dec!(100), dec!(1), wrong));
        }
    }

    #[test]
    fn stated_totals_require_exact_basis() {
        let share = dec!(123.45)
            .checked_div(dec!(1.234))
            .expect("representable");
        // The pair booking makes for `-1 HOOL {{100.04 USD}}`.
        assert!(BookedCost::try_new(share.clone(), dec!(100.04), dec!(-1)).is_err());
        assert!(BookedCost::try_new(share, dec!(100.04), dec!(-1)).is_err());
        // A consistent pair is a consistent pair either way.
        assert!(BookedCost::try_new(dec!(50), dec!(500), dec!(10)).is_ok());
        // Not a stated total: the strict check's diagnostic, unchanged.
        let strict = BookedCost::try_new(dec!(50), dec!(999), dec!(10)).unwrap_err();
        let stated = BookedCost::try_new(dec!(50), dec!(999), dec!(10)).unwrap_err();
        assert_eq!(strict, stated);
        // Zero units is still refused: nothing to divide the total over.
        assert!(BookedCost::try_new(dec!(7), dec!(0), dec!(0)).is_err());
    }

    #[test]
    fn booked_cost_detects_a_tiny_per_unit_difference() {
        let units = dec!(30000000000);
        let total = dec!(1.00);
        let per_unit = total.checked_div(&units).expect("representable");
        assert_eq!(&per_unit * &units, total);
        let booked = BookedCost::try_new(per_unit.clone(), total.clone(), units.clone())
            .expect("the nearest Number");
        assert_eq!(booked.total, total);
        // Negative units too: the check reads `|units|`.
        assert!(BookedCost::try_new(per_unit.clone(), total.clone(), -units.clone()).is_ok());

        let off = per_unit + Number::new(2, 28);
        let err = BookedCost::try_new(off, total, units).expect_err("two units off");
        assert_eq!(err.abs_diff, dec!(0.000000000000000006));

        let err = BookedCost::try_new(Number::ZERO, dec!(1), dec!(50000000000000000000000000000))
            .expect_err("a zero per-unit for a nonzero total");
        assert_eq!(err.abs_diff, dec!(1));
    }

    #[test]
    fn cost_number_per_unit_accessor() {
        assert_eq!(
            CostNumber::PerUnit { value: dec!(150) }.per_unit(),
            Some(dec!(150))
        );
        assert_eq!(CostNumber::Total { value: dec!(1500) }.per_unit(), None);
        let b = BookedCost::new(dec!(30), dec!(300), dec!(10));
        assert_eq!(CostNumber::PerUnitFromTotal(b).per_unit(), Some(dec!(30)));
    }

    #[test]
    fn cost_number_total_accessor() {
        assert_eq!(CostNumber::PerUnit { value: dec!(150) }.total(), None);
        assert_eq!(
            CostNumber::Total { value: dec!(1500) }.total(),
            Some(dec!(1500))
        );
        let b = BookedCost::new(dec!(30), dec!(300), dec!(10));
        assert_eq!(CostNumber::PerUnitFromTotal(b).total(), Some(dec!(300)));
    }

    #[test]
    fn cost_spec_resolve_per_unit_from_total_uses_per_unit_directly() {
        // Verifies the documented optimization: by `BookedCost::new`'s
        // invariant, b.per_unit == b.total / |units|, so resolve()
        // returns b.per_unit without redivision. The result must equal
        // what the `Total` arm would have computed.
        let b = BookedCost::new(dec!(30), dec!(300), dec!(10));
        let spec = CostSpec::empty()
            .with_number(CostNumber::PerUnitFromTotal(b))
            .with_currency("USD");

        let cost = spec.resolve(dec!(10), date(2024, 1, 15)).unwrap();
        assert_eq!(cost.number, dec!(30));
        assert_eq!(cost.currency, "USD");

        // Same shape via raw Total → same number after division.
        let total_spec = CostSpec::empty()
            .with_number(crate::CostNumber::Total { value: dec!(300) })
            .with_currency("USD");
        let total_cost = total_spec.resolve(dec!(10), date(2024, 1, 15)).unwrap();
        assert_eq!(cost.number, total_cost.number);
    }

    #[test]
    fn cost_spec_matches_per_unit_from_total() {
        // PerUnitFromTotal must match against a Cost by its per-unit
        // value (the lot's canonical number) — this is what lot
        // reduction code path needs.
        let cost = Cost::new(dec!(150.00), "USD")
            .with_date(date(2024, 1, 15))
            .with_label("lot1");

        let b = BookedCost::new(dec!(150), dec!(300), dec!(2));
        let spec = CostSpec::empty().with_number(CostNumber::PerUnitFromTotal(b));
        assert!(spec.matches(&cost));

        // Wrong per-unit: must not match.
        let wrong = BookedCost::new(dec!(160), dec!(320), dec!(2));
        let wrong_spec = CostSpec::empty().with_number(CostNumber::PerUnitFromTotal(wrong));
        assert!(!wrong_spec.matches(&cost));
    }

    #[test]
    fn cost_number_serde_emits_kind_tagged_shape() {
        // The unified wire shape across plugin-types, FFI-WASI, WASM,
        // and Python compat is `{"kind": "per_unit", "value": "100"}`
        // etc. This test pins that crate::CostNumber serde
        // matches — silent drift here breaks every downstream client.
        let pu = CostNumber::PerUnit { value: dec!(100) };
        let json = serde_json::to_value(pu).unwrap();
        assert_eq!(json["kind"], "per_unit", "PerUnit must use kind tag");

        let t = CostNumber::Total { value: dec!(1500) };
        let json = serde_json::to_value(t).unwrap();
        assert_eq!(json["kind"], "total");

        let b = BookedCost::new(dec!(150), dec!(300), dec!(2));
        let puft = CostNumber::PerUnitFromTotal(b);
        let json = serde_json::to_value(puft).unwrap();
        assert_eq!(json["kind"], "per_unit_from_total");
        assert_eq!(json["per_unit"], "150");
        assert_eq!(json["total"], "300");
    }

    #[test]
    fn cost_number_serde_round_trip() {
        // The cross-language wire contract is only honored if Rust
        // can also deserialize what it serialized. Pin the round-trip.
        for cn in [
            CostNumber::PerUnit { value: dec!(42) },
            CostNumber::Total { value: dec!(420) },
            CostNumber::PerUnitFromTotal(BookedCost::new(dec!(150), dec!(300), dec!(2))),
        ] {
            let json = serde_json::to_string(&cn).unwrap();
            let back: CostNumber = serde_json::from_str(&json).unwrap();
            assert_eq!(cn, back, "round trip lost data for {cn:?}");
        }
    }

    #[cfg(feature = "rkyv")]
    #[test]
    fn cost_number_rkyv_round_trip_preserves_all_variants() {
        // Cache v8 docstring claims tuple→struct variant migration is
        // byte-compatible (review A-4.1). Verify by round-tripping
        // each variant through rkyv archive bytes — if the
        // serialize/deserialize pair loses info or panics, the cache
        // claim is wrong and v8 must bump to v9.
        for cn in [
            CostNumber::PerUnit { value: dec!(150) },
            CostNumber::Total { value: dec!(1500) },
            CostNumber::PerUnitFromTotal(BookedCost::new(dec!(30), dec!(300), dec!(10))),
        ] {
            let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&cn).unwrap();
            let back: CostNumber =
                rkyv::from_bytes::<CostNumber, rkyv::rancor::Error>(&bytes).unwrap();
            assert_eq!(cn, back, "rkyv round-trip lost data for variant {cn:?}");
        }
    }

    #[cfg(feature = "rkyv")]
    #[test]
    fn cost_number_archived_bytes_snapshot() {
        // Layout snapshot: if rkyv's encoding ever changes (version
        // upgrade, attribute change, or accidental shape drift), this
        // test fires and CACHE_VERSION must bump (review A-4.1).
        // Each archived byte sequence is a fixed contract — any change
        // means existing cache files on user disks become invalid.
        let per_unit = CostNumber::PerUnit { value: dec!(150) };
        let per_unit_bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&per_unit).unwrap();
        assert!(
            !per_unit_bytes.is_empty(),
            "PerUnit must serialize to non-empty bytes"
        );

        let total = CostNumber::Total { value: dec!(1500) };
        let total_bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&total).unwrap();
        assert!(!total_bytes.is_empty());

        // Critical pin: PerUnit and Total of the same numeric value
        // serialize to different bytes (the discriminator must be
        // distinct). If they collide, the cache cannot distinguish
        // `{150 USD}` from `{{150 USD}}`.
        let pu_same = CostNumber::PerUnit { value: dec!(1500) };
        let pu_same_bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&pu_same).unwrap();
        assert_ne!(
            total_bytes.as_ref(),
            pu_same_bytes.as_ref(),
            "PerUnit and Total of the same value must serialize distinctly"
        );

        // PerUnitFromTotal must also be distinct from PerUnit-only.
        let booked = CostNumber::PerUnitFromTotal(BookedCost::new(dec!(150), dec!(300), dec!(2)));
        let booked_bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&booked).unwrap();
        let pu_only = CostNumber::PerUnit { value: dec!(150) };
        let pu_only_bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&pu_only).unwrap();
        assert_ne!(
            booked_bytes.as_ref(),
            pu_only_bytes.as_ref(),
            "PerUnitFromTotal and PerUnit must serialize distinctly (preserved total is load-bearing)"
        );
    }

    // Frozen byte fixtures for the v8 cache layout live alongside
    // CACHE_VERSION in `rustledger-loader::cache::tests` so the
    // version constant and the on-disk byte layout sit in one place
    // — see `cost_number_archived_bytes_match_v8_fixtures` there.

    #[test]
    fn cost_spec_display_renders_per_unit_from_total_as_per_unit() {
        // Python-beancount compat: post-booking display uses per-unit
        // form even though source was `{{...}}`. This pins the
        // documented format-amount.rs behavior.
        let b = BookedCost::new(dec!(150), dec!(300), dec!(2));
        let spec = CostSpec::empty()
            .with_number(CostNumber::PerUnitFromTotal(b))
            .with_currency("USD");
        let s = format!("{spec}");
        // Per-unit form: just the per_unit value, not `# total`.
        assert!(s.contains("150"), "expected per-unit 150 in {s}");
        assert!(!s.contains("# 300"), "must NOT render as `# total` ({s})");
    }
}

#[cfg(test)]
mod lot_cost_equality {
    use super::{Cost, CostNumber, CostSpec};
    use rustledger_core::{Number, dec};

    #[test]
    fn matches_uses_numeric_equality() {
        let values = [
            dec!(0),
            dec!(0.00),
            -dec!(0),
            -dec!(0.00),
            dec!(1),
            dec!(1.0),
            dec!(1.00),
            dec!(-1),
            dec!(-1.00),
            dec!(100),
            dec!(100.00),
            dec!(100.000),
            dec!(99.99),
            dec!(-99.99),
            dec!(0.1),
            dec!(0.10),
            dec!(0.01),
            Number::MAX,
            Number::MIN,
            Number::MAX - dec!(1),
            Number::MAX + 1,
            dec!(1) / dec!(3),
            dec!(2) / dec!(6),
        ];
        for a in &values {
            let spec = CostSpec::empty().with_number(CostNumber::PerUnit { value: a.clone() });
            for b in &values {
                assert_eq!(
                    spec.matches(&Cost::new(b.clone(), "EUR")),
                    a == b,
                    "{a} and {b}"
                );
            }
        }
    }

    #[test]
    fn rejects_nearby_fractional_lot_costs() {
        let third = dec!(1) / dec!(3);
        let spec = CostSpec::empty().with_number(CostNumber::PerUnit {
            value: third.clone(),
        });
        assert!(!spec.matches(&Cost::new(third + Number::new(1, 50), "EUR")));
    }
}
