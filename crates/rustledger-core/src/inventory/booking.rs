//! Booking method implementations for Inventory.
//!
//! This module contains the implementation of all booking methods (STRICT,
//! `STRICT_WITH_SIZE`, FIFO, LIFO, HIFO, AVERAGE, NONE) used to reduce positions
//! from an inventory.

use jiff::civil::Date as NaiveDate;
use rustledger_core::Number;

use smallvec::{SmallVec, smallvec};

use super::{
    BookingError, BookingMethod, BookingResult, Inventory, LotOrder, MatchedLots,
    check_average_spec_date_or_label,
};
use crate::fast_paths::FastPath;
use crate::{Amount, Cost, CostSpec, Currency, Position};

/// Which lots ordered selection may draw from.
///
/// A reduction written with a cost spec, even `{}`, sells only lots held at
/// cost: a cost-less position has no basis to sell it at (#2396). NONE booking
/// is the exception. It performs no lot matching at all and drains whatever
/// the account holds, cost-less positions included, so it asks for `Any`
/// rather than reaching them through `{}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LotScope {
    /// Only lots held at cost, matched by the spec: every booking method.
    CostHeld,
    /// Cost-less positions too: NONE's drain.
    Any,
}

/// How a reduction is narrowed beyond what its spec matches.
///
/// [`Among::ALL`] for every ordinary reduction, [`Among::costs`] for a
/// total-only one under `use_total_cost_lot_matching`
/// ([`Inventory::reduce_among`]), and [`Among::BOOKED`] for the realization of
/// a posting booking has already resolved ([`Inventory::reduce_booked`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Among<'a> {
    /// The per-unit costs the lots must be at, when narrowed.
    costs: Option<&'a [Number]>,
    /// The reduction realizes a booked posting, whose cost names the lot it
    /// was booked from ([`Self::narrowed_to_unlabeled`]).
    booked: bool,
    /// Only lots without a label.
    unlabeled: bool,
}

impl<'a> Among<'a> {
    /// Not narrowed: every lot the spec matches.
    pub(super) const ALL: Self = Self {
        costs: None,
        booked: false,
        unlabeled: false,
    };

    /// The realization of a booked posting; see [`Inventory::reduce_booked`].
    pub(super) const BOOKED: Self = Self {
        costs: None,
        booked: true,
        unlabeled: false,
    };

    /// Narrowed to the lots at one of `costs` per unit.
    pub(super) const fn costs(costs: &'a [Number]) -> Self {
        Self {
            costs: Some(costs),
            booked: false,
            unlabeled: false,
        }
    }

    /// For a booked reduction the STRICT methods would refuse as ambiguous:
    /// the narrowing to the lot its spec was booked from.
    ///
    /// Booking writes a reduction's cost from the lot it drew on, label
    /// included, so a booked spec without a label was booked from an
    /// UNLABELED lot. But a spec's missing label matches any label, so
    /// replayed, it matched a labelled lot at the same cost and date as well,
    /// and STRICT refused the very lots booking had just drained under the
    /// total-match exception. Beancount keys a position by its whole cost,
    /// label included, so each of its booked postings names exactly one
    /// position.
    ///
    /// `None` when there is nothing to narrow: not a booked reduction, a spec
    /// with a label (which already says which lots it means), or `matching`
    /// holding no unlabeled lot, or nothing else.
    fn narrowed_to_unlabeled(
        self,
        inv: &Inventory,
        spec: &CostSpec,
        matching: &[usize],
    ) -> Option<Self> {
        if !self.booked || spec.label.is_some() {
            return None;
        }
        let unlabeled = matching
            .iter()
            .filter(|&&i| {
                inv.positions[i]
                    .cost
                    .as_ref()
                    .is_some_and(|c| c.label.is_none())
            })
            .count();
        (unlabeled > 0 && unlabeled < matching.len()).then_some(Self {
            costs: self.costs,
            booked: false,
            unlabeled: true,
        })
    }
}

/// Whether lot `p` is among the lots a reduction is narrowed to; always, when
/// it is not narrowed.
fn cost_among(p: &Position, among: Among<'_>) -> bool {
    among.costs.is_none_or(|costs| {
        p.cost
            .as_ref()
            .is_some_and(|cost| costs.contains(&cost.number))
    }) && (!among.unlabeled || p.cost.as_ref().is_some_and(|c| c.label.is_none()))
}

fn pool_units<'a>(positions: impl IntoIterator<Item = &'a Position>) -> Number {
    positions.into_iter().map(|p| &p.units.number).sum()
}

fn sums_exactly_to(values: impl Iterator<Item = Number>, target: Number) -> bool {
    values.sum::<Number>() == target
}

/// Weighted-average cost of `positions` over `total_units`:
/// `Σ units × cost / total_units`, taken over the positions that carry a cost.
///
/// Returns `(avg_cost_per_unit, cost_currency)`, `None` if no position has a
/// cost, or `Err(CurrencyMismatch)` if their costs are in different currencies.
///
fn weighted_average_cost(
    positions: &[&Position],
    total_units: Number,
) -> Result<Option<(Number, Currency)>, BookingError> {
    let mut currency: Option<Currency> = None;
    let mut sum = Number::ZERO;
    for position in positions {
        let Some(cost) = &position.cost else { continue };
        if let Some(cc) = &currency
            && *cc != cost.currency
        {
            return Err(BookingError::CurrencyMismatch {
                expected: cc.clone(),
                got: cost.currency.clone(),
            });
        }
        currency.get_or_insert_with(|| cost.currency.clone());
        sum += &position.units.number * &cost.number;
    }
    let Some(cc) = currency else { return Ok(None) };
    let average = sum
        .checked_div(total_units)
        .ok_or_else(|| BookingError::ZeroQuantity {
            currency: cc.clone(),
        })?;
    Ok(Some((average, cc)))
}

/// A reduction computed from `&Inventory` but not yet applied.
///
/// The two variants mirror the two commit shapes the booking methods already
/// had: the single-lot path maintains its caches incrementally, the multi-lot
/// path rewrites lots and then rebuilds. Keeping them distinct means
/// splitting preview from commit costs the commit path nothing.
pub(super) enum ReductionPlan {
    /// One lot reduced to `new_units`.
    FromLot {
        /// Index of the lot in `positions`.
        idx: usize,
        /// What that lot's units number becomes.
        new_units: Number,
    },
    /// `(index, new units number)` pairs, applied in order.
    Updates(SmallVec<[(usize, Number); 1]>),
}

/// Whether `p` is in the pool an AVERAGE reduction of `units` draws from.
///
/// The pool is the SIDE being reduced: the lots whose sign is opposite the
/// reduction's, as every other method matches (`plan_merge` says so for
/// `{*}`). It used to be every lot of the currency, so on an account holding
/// both a long and a short, a sale from the long side averaged the short into
/// its basis, and the short vanished into the merged remainder (#2393). The
/// other side is not touched.
///
/// And only lots held at cost (#2396). A cost-less position has no basis:
/// counted into `total_units` but not the numerator, it pulled the average
/// down as if it cost nothing (10 at 100 plus 10 cost-less units booked a sale
/// at 50), and the pooled remainder then gave those units a cost they never
/// had. They stay out, untouched.
fn on_average_reduced_side(p: &Position, units: &Amount) -> bool {
    p.units.currency == units.currency
        && p.cost.is_some()
        && !p.is_empty()
        && p.units.number.is_sign_positive() != units.number.is_sign_positive()
}

/// What an AVERAGE reduction does to the inventory, computed without doing it
/// ([`Inventory::plan_average`]): the pool's lots go, and this comes back.
pub(super) struct AveragePlan {
    /// A single lot at the exact average cost, unless the pool was exhausted.
    remainder: Option<Position>,
}

/// What a `{*}` merge would do, computed without doing it.
///
/// The plan half of [`Inventory::reduce_merge`]; see [`Inventory::plan_merge`].
struct MergePlan {
    /// Slots that merge into the pool.
    matching_indices: std::collections::HashSet<usize>,
    /// Units held across those slots.
    total_units: Number,
    /// The pool's per-unit cost, or `None` when the lots carry no cost.
    pool: Option<Amount>,
}

impl Inventory {
    /// Try reducing positions without modifying the inventory.
    ///
    /// The read-only preview of [`Self::reduce`]: returns exactly what
    /// `reduce` would return — the same matched lots and cost basis on
    /// success, the same error otherwise — without mutating `self`.
    ///
    /// Implemented as `reduce` on a clone, so it is equivalent BY
    /// CONSTRUCTION. It previously re-implemented every booking method's
    /// selection logic in a parallel `try_*` tree, which drifted from the
    /// mutating path in three places (STRICT ambiguity, NONE shorting, `{*}`
    /// merge dispatch) — the recurring one-logic-two-paths class (#1648,
    /// #1663, #1686). The clone is cheap: `positions` is an
    /// `imbl::Vector`, so cloning is O(1) structural sharing and `reduce`'s
    /// copy-on-write rebuild touches only the clone. The
    /// `try_reduce_predicts_reduce` property test pins the equivalence.
    ///
    /// # Arguments
    ///
    /// * `units` - The units to reduce (negative for selling)
    /// * `cost_spec` - Optional cost specification for matching lots
    /// * `method` - The booking method to use
    ///
    /// # Errors
    ///
    /// Exactly the errors [`Self::reduce`] would return for the same input.
    pub fn try_reduce(
        &self,
        units: &Amount,
        cost_spec: Option<&CostSpec>,
        method: BookingMethod,
    ) -> Result<BookingResult, BookingError> {
        self.try_reduce_in(units, cost_spec, method, Among::ALL)
    }

    /// [`Self::try_reduce`] narrowed to the lots at `costs`; see
    /// [`Self::reduce_among`].
    ///
    /// # Errors
    ///
    /// Exactly the errors [`Self::reduce_among`] would return for the same
    /// input.
    pub fn try_reduce_among(
        &self,
        units: &Amount,
        cost_spec: Option<&CostSpec>,
        method: BookingMethod,
        costs: &[Number],
    ) -> Result<BookingResult, BookingError> {
        self.try_reduce_in(units, cost_spec, method, Among::costs(costs))
    }

    /// The per-unit costs a total-only reduction may draw from under the
    /// experimental `use_total_cost_lot_matching` option (beancount#1055).
    ///
    /// `units` is the reduction, signed as written, and `total` the total its
    /// `{{total}}` states. A lot is a candidate when it could take the
    /// reduction (same commodity, opposite sign, held at cost), `spec` matches
    /// it on everything but the number (currency, date, label: `spec`'s number
    /// is ignored), and its per-unit cost times `|units|` comes to `total`
    /// exactly. All otherwise eligible lots at that cost remain candidates.
    #[must_use]
    pub fn stated_total_lot_costs(
        &self,
        units: &Amount,
        spec: &CostSpec,
        total: Number,
    ) -> SmallVec<[Number; 2]> {
        let mut costs: SmallVec<[Number; 2]> = SmallVec::new();
        if units.number.is_zero() {
            return costs;
        }
        let others = CostSpec {
            number: None,
            ..spec.clone()
        };
        for (_, p) in self.positions.iter_slots() {
            let Some(cost) = p.cost.as_ref() else {
                continue;
            };
            if p.units.currency != units.currency
                || p.is_empty()
                || !p.can_reduce(units)
                || !others.matches(cost)
                || !crate::matches_stated_total(
                    cost.number.clone(),
                    units.number.clone(),
                    total.clone(),
                )
            {
                continue;
            }
            // Exact, so two lots equally far from the target tie exactly.
            costs.push(cost.number.clone());
            break;
        }
        costs
    }

    fn try_reduce_in(
        &self,
        units: &Amount,
        cost_spec: Option<&CostSpec>,
        method: BookingMethod,
        costs: Among<'_>,
    ) -> Result<BookingResult, BookingError> {
        let spec = cost_spec.cloned().unwrap_or_default();

        // Planned methods answer from `&self`. The rest still preview by
        // cloning — correct, just O(lots). Converting them is mechanical and
        // follows the same shape; these are simply not the ones the profiling
        // shapes exercise.
        if spec.merge {
            return self.clone().reduce(units, cost_spec, method);
        }
        match method {
            BookingMethod::Strict => self.plan_strict(units, &spec, costs).map(|(r, _)| r),
            BookingMethod::Fifo => self
                .plan_ordered(units, &spec, LotOrder::Date, costs)
                .map(|(r, _)| r),
            BookingMethod::Lifo => self
                .plan_ordered(units, &spec, LotOrder::DateDescending, costs)
                .map(|(r, _)| r),
            BookingMethod::Hifo => self.plan_hifo(units, &spec, costs).map(|(r, _)| r),
            BookingMethod::StrictWithSize => self
                .plan_strict_with_size(units, &spec, costs)
                .map(|(r, _)| r),
            // The spec check `reduce` makes for AVERAGE first, then the plan.
            // Planned (`FastPath::Average`); off, a copy reduced as before
            // #3227, and under verify mode both, held to the same result.
            BookingMethod::Average if crate::fast_paths::plain(FastPath::Average) => {
                check_average_spec_date_or_label(&spec, units)?;
                self.plan_average(units).map(|(r, _)| r)
            }
            BookingMethod::Average => {
                let canonical = self.clone().reduce(units, cost_spec, method);
                if crate::fast_paths::on(FastPath::Average) {
                    let planned = check_average_spec_date_or_label(&spec, units)
                        .and_then(|()| self.plan_average(units).map(|(r, _)| r));
                    crate::verify_assert_eq!(
                        FastPath::Average,
                        format!("{planned:?}"),
                        format!("{canonical:?}"),
                        "plan_average's preview of a sale of {units} differs from the \
                         reduction of a copy"
                    );
                }
                canonical
            }
            BookingMethod::None => self.clone().reduce(units, cost_spec, method),
        }
    }

    /// Apply a [`ReductionPlan`] produced by one of the `plan_*` methods.
    fn commit_plan(&mut self, plan: &ReductionPlan, units: &Amount) {
        match plan {
            ReductionPlan::FromLot { idx, new_units } => {
                self.commit_from_lot(*idx, units, new_units.clone());
            }
            ReductionPlan::Updates(updates) => self.commit_updates(updates),
        }
    }

    /// STRICT booking: require exactly one matching lot, unless either:
    ///
    /// - all matching lots are identical in cost, in which case the choice
    ///   between them is irrelevant and we fall back to the same ordering as
    ///   FIFO (oldest `cost.date` first — see [`Self::reduce_ordered`]), or
    /// - the reduction exactly matches the total units available across the
    ///   matching lots (full liquidation), in which case all of them may be
    ///   drained together without ambiguity.
    ///
    /// If multiple lots with *different* costs match and the reduction does
    /// not qualify for the full-liquidation exception — for example a
    /// wildcard reduction `-5 AAPL {}` against an inventory holding both
    /// `{150 USD}` and `{160 USD}` — the reduction is genuinely ambiguous and
    /// we return `AmbiguousMatch`, matching Python beancount's
    /// `AmbiguousMatchError` and the formal `STRICTCorrect.tla` specification.
    ///
    /// # The "interchangeable lots" heuristic
    ///
    /// We treat two matched lots as interchangeable when their `(cost.number,
    /// cost.currency)` agree — the user-visible monetary identity. We
    /// deliberately ignore `cost.date` and `cost.label`: the user's cost spec
    /// could not have constrained those fields without naming them, so two
    /// lots that differ only on date/label could not have been distinguished
    /// by the spec the user wrote, and the date-ordered fallback is
    /// unambiguous within that equivalence class.
    ///
    /// A stricter spec-derived check would compare each pair of matched lots
    /// on every cost field the spec did *not* constrain. The simpler
    /// number+currency check matches Python beancount's behavior for the
    /// real-world cases we know about (see
    /// `test_reduce_strict_multiple_match_with_identical_costs_uses_fifo` and
    /// the `test_validate_multiple_lot_match_uses_fifo` integration test for
    /// the same-cost-different-date case).
    pub(super) fn reduce_strict(
        &mut self,
        units: &Amount,
        spec: &CostSpec,
        costs: Among<'_>,
    ) -> Result<BookingResult, BookingError> {
        let (result, plan) = self.plan_strict(units, spec, costs)?;
        self.commit_plan(&plan, units);
        Ok(result)
    }

    /// The read-only half of [`Self::reduce_strict`].
    ///
    /// STRICT is a dispatcher: one match delegates to the single-lot path,
    /// financially-interchangeable or wholly-consumed multi-matches fall back
    /// to FIFO ordering, and anything else is ambiguous and mutates nothing.
    /// This mirrors that dispatch by delegating to the same two planners the
    /// mutating path uses. See [`Self::plan_from_lot`] for why the selection
    /// logic must not be duplicated into `try_reduce`.
    pub(super) fn plan_strict(
        &self,
        units: &Amount,
        spec: &CostSpec,
        costs: Among<'_>,
    ) -> Result<(BookingResult, ReductionPlan), BookingError> {
        // Candidates from the cost index when the spec names a per-unit cost,
        // otherwise every lot — a spec without one can match anything. Both
        // arms apply the SAME predicate, so the index never decides a match;
        // it only narrows what the predicate is run on.
        //
        // That asymmetry is the whole safety argument, and it only runs one
        // way. A STALE entry is harmless: it names a tombstone or a lot that
        // no longer matches, and the predicate discards it. A MISSING entry is
        // NOT: the lot is never offered to the predicate at all, so a
        // reduction that should have matched it reports no matching lot or
        // books as an augmentation and duplicates the position. Index
        // maintenance is therefore a correctness obligation, not an
        // optimization — `draining_a_lot_removes_it_from_the_cost_index` and
        // the `add`/rebuild mutations are what hold it.
        let matching_indices: Vec<usize> = match self.cost_candidates(units, spec) {
            Some(slots) => slots
                .into_iter()
                .filter(|i| {
                    // `get`, not `[]`: indexing a tombstone panics, and a
                    // stale entry must not be able to crash on user data. With
                    // `get` it is merely a wasted candidate, which the
                    // predicate discards anyway.
                    self.positions.get(*i).is_some_and(|p| {
                        p.units.currency == units.currency
                            && !p.is_empty()
                            && p.can_reduce(units)
                            && p.matches_cost_spec(spec)
                            && cost_among(p, costs)
                    })
                })
                .collect(),
            None => self
                .positions
                .iter_slots()
                .filter(|(_, p)| {
                    p.units.currency == units.currency
                        && !p.is_empty()
                        && p.can_reduce(units)
                        && p.matches_cost_spec(spec)
                        && cost_among(p, costs)
                })
                .map(|(i, _)| i)
                .collect(),
        };

        match matching_indices.len() {
            0 => Err(BookingError::NoMatchingLot {
                currency: units.currency.clone(),
                cost_spec: spec.clone(),
            }),
            1 => {
                let idx = matching_indices[0];
                let (result, new_units) = self.plan_from_lot(idx, units)?;
                Ok((result, ReductionPlan::FromLot { idx, new_units }))
            }
            n => {
                // Two or more lots match, so the spec the user wrote does not
                // name one. STRICT's contract is to refuse to guess, and this
                // arm is deliberately the whole of it — the only escape is the
                // total-match exception below.
                //
                // The one escape besides that is lots which are identical in
                // EVERY cost field — number, currency, date and label. Those
                // are indistinguishable by construction, so draining them in
                // date order cannot be observed.
                //
                // This used to compare the number and currency ALONE, on the
                // stated grounds that "the user could not have observed a
                // different outcome" and that "beancount falls back to FIFO in
                // that case". Both were wrong (#2097). Beancount's
                // `booking_method_STRICT` has no fallback at all: more than one
                // match is the total-match exception or an
                // `AmbiguousMatchError`. And ignoring the date made the outcome
                // very much observable — selling 16 of
                // `4 GLOB {74.09, 2022-05-10}` + `16 GLOB {74.09, 2024-02-09}`
                // leaves 4 GLOB dated 2024 under FIFO and 4 GLOB dated 2022
                // under any other choice. Same cost basis, which is what made
                // it quiet, but a different HOLDING PERIOD — and this codebase
                // acts on holding periods, in `report capgains`'s short/long
                // split and in the per-lot IRR eligibility predicate. That is a
                // tax-visible decision, made silently, under the one booking
                // method whose entire purpose is to make the user state it.
                //
                // Why keep the narrowed form rather than delete it outright:
                // beancount's `Inventory` is keyed by `(currency, cost)`, so
                // two buys of the same commodity at the same price on the same
                // day are ONE position there and can never be ambiguous. Ours
                // stays two lots, so deleting this arm would reject a ledger
                // beancount accepts — a very ordinary one. Comparing the full
                // cost reproduces beancount's observable behavior without
                // changing how positions are stored; merging them at `add`
                // would be the more faithful model and a much larger change
                // (`Inventory::len` counts lots, and `currency_accounts`
                // branches on it).
                //
                // The user disambiguates by naming the lot: `{74.09 USD,
                // 2022-05-10}`, a label, or an account booked FIFO/HIFO if
                // they genuinely do not care which goes.
                let first_cost = self.positions[matching_indices[0]].cost.as_ref();
                let all_indistinguishable = matching_indices
                    .iter()
                    .skip(1)
                    .all(|&i| self.positions[i].cost.as_ref() == first_cost);

                if all_indistinguishable {
                    let (result, updates) =
                        self.plan_ordered(units, spec, LotOrder::Date, costs)?;
                    return Ok((result, ReductionPlan::Updates(updates)));
                }

                // Total match exception: if the reduction equals the sum of all
                // matching lots, every matched lot is consumed, so no lot
                // survives to carry a date and the choice cannot be observed.
                // Beancount has this same exception, and for the same reason.
                //
                // The lots are listed in the order they were added, as
                // beancount lists them (its inventory is an insertion-ordered
                // map), so the booked postings come out in its order: by date
                // they put a later-added, earlier-dated lot first.
                if sums_exactly_to(
                    matching_indices
                        .iter()
                        .map(|&i| self.positions[i].units.number.abs()),
                    units.number.abs(),
                ) {
                    let (result, updates) =
                        self.plan_ordered(units, spec, LotOrder::Slot, costs)?;
                    return Ok((result, ReductionPlan::Updates(updates)));
                }

                // A BOOKED posting is not ambiguous: its cost was written from
                // the one lot booking drew it from. Only its missing label can
                // make it match more, and that names an unlabeled lot (see
                // `Among::narrowed_to_unlabeled`). Last, so a booked spec that
                // would book on its own still books exactly as written.
                if let Some(narrowed) = costs.narrowed_to_unlabeled(self, spec, &matching_indices) {
                    return self.plan_strict(units, spec, narrowed);
                }

                Err(BookingError::AmbiguousMatch {
                    num_matches: n,
                    currency: units.currency.clone(),
                })
            }
        }
    }

    /// `STRICT_WITH_SIZE` booking: like STRICT, but exact-size matches accept oldest lot.
    /// `STRICT_WITH_SIZE`: an explicit cost, disambiguated by lot size.
    ///
    /// Planned from `&self` so `try_reduce` can preview it without copying the
    /// inventory. It used to be reachable only through `self.clone().reduce()`
    /// — an O(lots) copy per reducing posting, which is quadratic across a
    /// ledger and was most of this method's cost (#2091). The conversion is the
    /// one #2061 left as "mechanical" when it split STRICT, FIFO and LIFO.
    pub(super) fn plan_strict_with_size(
        &self,
        units: &Amount,
        spec: &CostSpec,
        costs: Among<'_>,
    ) -> Result<(BookingResult, ReductionPlan), BookingError> {
        // Narrow through the cost index before filtering, the way `plan_strict`
        // does. This walked every slot in the account on every reduction. A
        // spec naming a cost has a handful of candidates; one that names none
        // still scans, because it can match anything.
        let candidates: Vec<usize> = self.cost_candidates(units, spec).unwrap_or_else(|| {
            self.positions
                .iter_slots()
                .filter(|(_, p)| p.units.currency == units.currency)
                .map(|(i, _)| i)
                .collect()
        });
        let matching_indices: Vec<usize> = candidates
            .into_iter()
            .filter(|&i| {
                self.positions.get(i).is_some_and(|p| {
                    p.units.currency == units.currency
                        && !p.is_empty()
                        && p.can_reduce(units)
                        && p.matches_cost_spec(spec)
                        && cost_among(p, costs)
                })
            })
            .collect();

        let from_lot = |idx: usize| {
            self.plan_from_lot(idx, units)
                .map(|(result, new_units)| (result, ReductionPlan::FromLot { idx, new_units }))
        };

        match matching_indices.len() {
            0 => Err(BookingError::NoMatchingLot {
                currency: units.currency.clone(),
                cost_spec: spec.clone(),
            }),
            1 => from_lot(matching_indices[0]),
            n => {
                // A lot of exactly the reduction's size disambiguates. When
                // SEVERAL do, the OLDEST wins — beancount sorts the size
                // matches by `cost.date` and takes the first, and the choice
                // is observable in both the basis realized and the holding
                // period of whatever survives.
                //
                // This used to take the first candidate in slot order, which
                // is insertion order. That is usually date order and so
                // usually agreed by accident, but a lot carrying an explicit
                // cost date (`{100.00 USD, 2030-01-01}`) is inserted when its
                // transaction is booked and dated whenever the user said. Buy
                // 10 X {100.00, 2030-01-01} then 10 X {200.00, 2020-01-01} and
                // sell 10 X {}: beancount sells the 2020 lot and leaves 1000
                // USD of basis, slot order sells the 2030 lot and leaves 2000.
                // Neither reports anything.
                //
                // Ties break on slot index so the result stays deterministic
                // when two size matches share a date; `None` dates sort last,
                // since a booked lot always has one and an unbooked lot is not
                // the one the user meant.
                let exact = matching_indices
                    .iter()
                    .copied()
                    .filter(|&i| self.positions[i].units.number.abs() == units.number.abs())
                    .min_by_key(|&i| {
                        (
                            self.positions[i]
                                .cost
                                .as_ref()
                                .and_then(|c| c.date)
                                .map_or((1, NaiveDate::MAX), |d| (0, d)),
                            i,
                        )
                    });
                if let Some(idx) = exact {
                    return from_lot(idx);
                }
                // Total match exception: selling the whole matched inventory
                // makes the choice of lot irrelevant. Listed in the order the
                // lots were added, as STRICT lists them (see there).
                if sums_exactly_to(
                    matching_indices
                        .iter()
                        .map(|&i| self.positions[i].units.number.abs()),
                    units.number.abs(),
                ) {
                    let (result, updates) =
                        self.plan_ordered(units, spec, LotOrder::Slot, costs)?;
                    return Ok((result, ReductionPlan::Updates(updates)));
                }
                // A booked posting names its lot; see STRICT.
                if let Some(narrowed) = costs.narrowed_to_unlabeled(self, spec, &matching_indices) {
                    return self.plan_strict_with_size(units, spec, narrowed);
                }
                Err(BookingError::AmbiguousMatch {
                    num_matches: n,
                    currency: units.currency.clone(),
                })
            }
        }
    }

    pub(super) fn reduce_strict_with_size(
        &mut self,
        units: &Amount,
        spec: &CostSpec,
        costs: Among<'_>,
    ) -> Result<BookingResult, BookingError> {
        let (result, plan) = self.plan_strict_with_size(units, spec, costs)?;
        self.commit_plan(&plan, units);
        Ok(result)
    }

    pub(super) fn reduce_fifo(
        &mut self,
        units: &Amount,
        spec: &CostSpec,
        costs: Among<'_>,
    ) -> Result<BookingResult, BookingError> {
        self.reduce_ordered(units, spec, LotOrder::Date, costs)
    }

    /// LIFO booking: reduce from newest lots first.
    pub(super) fn reduce_lifo(
        &mut self,
        units: &Amount,
        spec: &CostSpec,
        costs: Among<'_>,
    ) -> Result<BookingResult, BookingError> {
        self.reduce_ordered(units, spec, LotOrder::DateDescending, costs)
    }

    /// HIFO booking: reduce from highest-cost lots first.
    /// HIFO booking: take from the most expensive lots first.
    ///
    /// The plan half of the ordered walk with a cost key, which is all HIFO
    /// ever was. It used to carry its own copy of that walk — scan every slot,
    /// sort the survivors by cost, sum them for sufficiency, then take — which
    /// is O(lots) per reduction and was 18s on a 20,000-transaction ledger
    /// against FIFO's 0.27s (#2091). Sharing `plan_ordered` gives it the
    /// maintained index, the early stop, and a plan half so `try_reduce` can
    /// preview without cloning the inventory.
    pub(super) fn plan_hifo(
        &self,
        units: &Amount,
        spec: &CostSpec,
        costs: Among<'_>,
    ) -> Result<(BookingResult, SmallVec<[(usize, Number); 1]>), BookingError> {
        self.plan_ordered(units, spec, LotOrder::CostDescending, costs)
    }

    pub(super) fn reduce_hifo(
        &mut self,
        units: &Amount,
        spec: &CostSpec,
        costs: Among<'_>,
    ) -> Result<BookingResult, BookingError> {
        let (result, updates) = self.plan_hifo(units, spec, costs)?;
        self.commit_updates(&updates);
        Ok(result)
    }

    pub(super) fn reduce_ordered(
        &mut self,
        units: &Amount,
        spec: &CostSpec,
        order: LotOrder,
        costs: Among<'_>,
    ) -> Result<BookingResult, BookingError> {
        self.reduce_ordered_in(units, spec, order, LotScope::CostHeld, costs)
    }

    /// [`Self::reduce_ordered`] over a chosen set of lots; see [`LotScope`].
    fn reduce_ordered_in(
        &mut self,
        units: &Amount,
        spec: &CostSpec,
        order: LotOrder,
        scope: LotScope,
        costs: Among<'_>,
    ) -> Result<BookingResult, BookingError> {
        let (result, updates) = self.plan_ordered_in(units, spec, order, scope, costs)?;
        self.commit_updates(&updates);
        Ok(result)
    }

    /// The read-only half of [`Self::reduce_ordered`]: pick the lots, check
    /// sufficiency, and compute what would be matched — without touching a
    /// single position.
    ///
    /// Returns the result alongside `(index, new units number)` pairs for the
    /// caller to apply. See [`Self::plan_from_lot`] for why the split exists
    /// and why the selection logic must not be duplicated into `try_reduce`.
    pub(super) fn plan_ordered(
        &self,
        units: &Amount,
        spec: &CostSpec,
        order: LotOrder,
        costs: Among<'_>,
    ) -> Result<(BookingResult, SmallVec<[(usize, Number); 1]>), BookingError> {
        self.plan_ordered_in(units, spec, order, LotScope::CostHeld, costs)
    }

    /// [`Self::plan_ordered`] over a chosen set of lots; see [`LotScope`].
    fn plan_ordered_in(
        &self,
        units: &Amount,
        spec: &CostSpec,
        order: LotOrder,
        scope: LotScope,
        costs: Among<'_>,
    ) -> Result<(BookingResult, SmallVec<[(usize, Number); 1]>), BookingError> {
        // Exact subtraction preserves even a fractional last take (#2554).
        let mut remaining = units.number.abs();
        let mut matched: MatchedLots = SmallVec::new();
        let mut cost_basis = Number::ZERO;
        let mut cost_currency = None;

        // Candidates in FIFO order.
        //
        // `ordered_index` already holds this currency's lots — every one of
        // them, cost-less included, since an empty spec matches those too — in
        // (date, slot) order, so the common path neither scans every slot nor
        // sorts per call. It did both, once per reduction, and `{}` is how
        // FIFO sells are written — so that was the normal case (#2083).
        //
        // The predicate still runs per candidate: the index knows nothing
        // about sign, emptiness or what this spec matches, and a stale entry
        // for a drained lot is expected, since removal is best-effort.
        let scanned: Option<Vec<usize>> =
            if self.ordered_candidates(&units.currency, order).is_some() {
                None
            } else {
                // No index — a shared snapshot, or one never rebuilt. Scanning is
                // the only correct answer, and it is what this always did.
                let mut all: Vec<usize> = self
                    .positions
                    .iter_slots()
                    .filter(|(_, p)| p.units.currency == units.currency)
                    .map(|(i, _)| i)
                    .collect();
                all.sort_by_key(|&i| (self.order_key(order, i), i));
                Some(all)
            };
        let (front, back): (&[usize], &[usize]) = match &scanned {
            Some(all) => (all, &[]),
            None => self
                .ordered_candidates(&units.currency, order)
                .expect("the branch above proved it is Some"),
        };

        let keeps = |i: usize| {
            self.positions.get(i).is_some_and(|p| {
                p.units.currency == units.currency
                    && !p.is_empty()
                    && p.units.number.signum() != units.number.signum()
                    && match scope {
                        LotScope::CostHeld => p.matches_cost_spec(spec),
                        LotScope::Any => p.cost.is_none() || p.matches_cost_spec(spec),
                    }
                    && cost_among(p, costs)
            })
        };

        // Sufficiency used to be checked up front, by summing every matching
        // lot before taking any. That was needed when this function mutated;
        // since the plan/commit split (#2061) it only computes and the caller
        // commits, so exhausting the walk reports the same shortfall with the
        // same total, having visited the same lots. The invariant it protected
        // — a failed reduction leaves the inventory untouched — is structural
        // now, and `booking_properties.rs` still pins it.
        let mut updates: SmallVec<[(usize, Number); 1]> = SmallVec::new();
        let mut seen_any = false;

        // Always forward. The direction of a method lives in its `order_key`,
        // never here: reversing the WALK reverses the slot tiebreak along with
        // the sort key, which is how LIFO came to take the last of two
        // same-date lots while FIFO and HIFO take the first (#2115).
        for idx in front.iter().chain(back).copied() {
            if !keeps(idx) {
                continue;
            }
            seen_any = true;
            let pos = &self.positions[idx];
            let available = pos.units.number.abs();
            let take = remaining.clone().min(available);

            if let Some(cost) = &pos.cost {
                if cost_currency.is_none() {
                    cost_currency = Some(cost.currency.clone());
                }
                cost_basis += &take * &cost.number;
            }

            // Record what we matched
            let (taken, _) = pos.split(take.clone() * pos.units.number.signum());
            matched.push(taken);

            // What the lot WOULD become. Recorded rather than applied so the
            // preview path can run this same loop against `&self`.
            let reduction = if units.number.is_sign_negative() {
                -take.clone()
            } else {
                take.clone()
            };
            updates.push((idx, &pos.units.number + reduction));
            remaining -= take;
            if remaining.is_zero() {
                break;
            }
        }

        // No lot of this currency matched the spec at all.
        if !seen_any {
            return Err(BookingError::NoMatchingLot {
                currency: units.currency.clone(),
                cost_spec: spec.clone(),
            });
        }
        if !remaining.is_zero() {
            return Err(BookingError::InsufficientUnits {
                currency: units.currency.clone(),
                requested: units.number.abs(),
                available: matched.iter().map(|p| p.units.number.abs()).sum(),
            });
        }

        Ok((
            BookingResult {
                matched,
                cost_basis: cost_currency.map(|c| Amount::new(cost_basis, c)),
            },
            updates,
        ))
    }

    /// Apply `(index, new units)` pairs from a plan, then restore the caches.
    ///
    /// `retain` + `rebuild_index` exactly as the fused `reduce_ordered` did —
    /// the multi-lot path always paid an O(lots) cache rebuild, and changing
    /// that is a separate question from removing the preview's clone.
    /// Apply a multi-lot plan, repairing the caches rather than rebuilding
    /// them.
    ///
    /// This used to `retain` away the drained lots and then `rebuild_index()`,
    /// which is two walks of every slot plus a rehash of every key — per
    /// reduction. In a FIFO ledger, where reductions are frequent and lots
    /// accumulate, that is the whole cost: 20k transactions took 8.9s, of
    /// which 7.1s was the rebuild (#2083).
    ///
    /// `updates` already names every slot that changed, so the repair is
    /// proportional to the lots the reduction touched rather than to the lots
    /// the account holds. Same treatment `commit_from_lot` got in #2063, for
    /// the same reason; this is the multi-lot half of that change.
    fn commit_updates(&mut self, updates: &[(usize, Number)]) {
        // Every update names a lot of the same currency, because every producer
        // of `ReductionPlan::Updates` filters on `units.currency` before
        // planning. This repair DEPENDS on that — it adjusts one currency's
        // running total — where the old `rebuild_index()` recomputed them all
        // and so could not notice the invariant being violated.
        //
        // Checked here rather than after the loop: by then the drained lots are
        // tombstones, and indexing one panics.
        debug_assert!(
            updates.windows(2).all(|pair| {
                self.positions[pair[0].0].units.currency == self.positions[pair[1].0].units.currency
            }),
            "commit_updates was given lots of more than one currency; the units \
             cache is adjusted per currency and would silently drift",
        );

        let mut currency = None;
        // Sum each lot change to preserve the scale of the lots.
        let delta: Number = updates
            .iter()
            .map(|(idx, new)| new.clone() - self.positions[*idx].units.number.clone())
            .sum();

        for (idx, new_units) in updates.iter().cloned() {
            if currency.is_none() {
                currency = Some(self.positions[idx].units.currency.clone());
            }

            // Drop the old classification before overwriting: a reduction can
            // take a lot through zero and flip its sign bucket.
            self.sign_index_bump(idx, -1);
            self.positions[idx].units.number = new_units;
            self.sign_index_bump(idx, 1);

            if self.positions[idx].is_empty() {
                self.sign_index_bump(idx, -1);
                self.cost_index_remove(idx);
                self.positions.remove(idx);
                // Removal leaves a tombstone, so no surviving lot is
                // renumbered and only the entry naming this lot has to go.
                // NONE's drain (`LotScope::Any`) can empty a cost-less
                // position, so this map can name it.
                self.units_cache
                    .values_mut()
                    .filter(|stats| stats.simple_slot == Some(idx))
                    .for_each(|stats| stats.simple_slot = None);
            }
        }

        if let Some(currency) = currency
            && let Some(stats) = self.units_cache.get_mut(&currency)
        {
            stats.total += delta;
        }
    }

    /// AVERAGE booking: merge all lots of the currency.
    ///
    /// Stricter than Python: beancount does NOT implement this method.
    /// `beancount.parser.booking_method.booking_method_AVERAGE` raises
    /// `AmbiguousMatchError("AVERAGE method is not supported")`, with the real
    /// implementation left commented out ("DISABLED - This is the code for
    /// AVERAGE, which is currently disabled"). `Booking.AVERAGE` exists in the
    /// enum and is accepted in an `open` directive, so a ledger declaring it
    /// parses and then books nothing.
    ///
    /// Two consequences worth knowing before changing anything here:
    ///
    /// * The compat oracle cannot referee this. There is no reference answer
    ///   to diff against, so correctness rests on the definition — the merged
    ///   lot's cost is the cost-weighted average of the lots it replaces — and
    ///   on the two rledger surfaces agreeing.
    /// * That is exactly why #1985 survived: BQL netted by lot key and produced
    ///   a dangling negative position where reports produced the merged lot,
    ///   and no differential test could see it. The internal parity guard
    ///   (`query_report_realization_parity_test`) is what caught it.
    pub(super) fn reduce_average(&mut self, units: &Amount) -> Result<BookingResult, BookingError> {
        let (result, plan) = self.plan_average(units)?;
        self.commit_average(units, plan);
        Ok(result)
    }

    /// The read-only half of [`Self::reduce_average`]: the pool, its average,
    /// the basis taken and what remains, without touching a position.
    ///
    /// Split out so `try_reduce` previews an AVERAGE sale from `&self`, as it
    /// does every planned method. It used to preview by `self.clone().reduce()`:
    /// a copy of the account, the whole mutating reduction on it (the
    /// `retain`, the remainder lot and a `rebuild_index` of every cache), then
    /// the copy dropped. Booking previews every AVERAGE sale before applying
    /// it, so that was paid on every sale, and was a quarter of `rledger
    /// check` on the booking benchmark's 10K AVERAGE ledger. See
    /// [`Self::plan_from_lot`] for why the selection must not be duplicated
    /// into `try_reduce` instead.
    pub(super) fn plan_average(
        &self,
        units: &Amount,
    ) -> Result<(BookingResult, AveragePlan), BookingError> {
        let matching: Vec<_> = self
            .positions
            .iter()
            .filter(|p| on_average_reduced_side(p, units))
            .collect();

        let total_units = pool_units(matching.iter().copied());

        if total_units.is_zero() {
            return Err(BookingError::InsufficientUnits {
                currency: units.currency.clone(),
                requested: units.number.abs(),
                available: Number::ZERO,
            });
        }

        let reduction = units.number.abs();
        if reduction > total_units.abs() {
            return Err(BookingError::InsufficientUnits {
                currency: units.currency.clone(),
                requested: reduction,
                available: total_units.abs(),
            });
        }

        let avg = weighted_average_cost(&matching, total_units.clone())?;
        let cost_basis = avg
            .as_ref()
            .map(|(avg_cost, currency)| Amount::new(&reduction * avg_cost, currency.clone()));

        // Build a position of `number` units of the reduced currency at the
        // average cost (or costless if the lots had no cost).
        let at_avg_cost = |number: Number| -> Position {
            let amount = Amount::new(number, units.currency.clone());
            match &avg {
                Some((avg_cost, currency)) => {
                    Position::with_cost(amount, Cost::new(avg_cost.clone(), currency.clone()))
                }
                None => Position::simple(amount),
            }
        };

        // A reduction under AVERAGE matches a SINGLE synthetic lot of the
        // reduced quantity at the average cost, not every underlying lot.
        // Returning the full lot set made the consumer (book.rs) expand the
        // reduction into one posting per lot and remove the entire position
        // (and book a garbage gain). The taken units carry the *inventory* sign
        // (`total_units.signum()`), matching the FIFO/ordered convention — so
        // covering a short (negative pool) yields a negative matched lot.
        let matched: MatchedLots = smallvec![at_avg_cost(reduction * total_units.signum())];

        let new_units = total_units.clone() + units.number.clone();

        // The remainder (if non-zero) at the average cost, so a later
        // reduction sees the correct basis instead of a costless position.
        let remainder = (!new_units.is_zero()).then(|| at_avg_cost(new_units));

        Ok((
            BookingResult {
                matched,
                cost_basis,
            },
            AveragePlan { remainder },
        ))
    }

    /// Apply an [`AveragePlan`] from [`Self::plan_average`] for `units`.
    ///
    /// The pool's lots go and the remainder comes back, each kept in the cost
    /// index as it moves. This used to `rebuild_index()` instead, re-hashing
    /// every lot of every commodity in the account into a fresh cost index on
    /// every AVERAGE sale (a tenth of `rledger check` on the booking
    /// benchmark's 10K AVERAGE ledger). The
    /// running totals ARE recomputed, as the rebuild did, because the rebuild
    /// also gave every currency's total the scale of the lots now held, which
    /// a running total need not have; skipping that would change what a
    /// later balance check prints. An account with an ordered index (one an
    /// ordered method reduced) still rebuilds: AVERAGE never builds one.
    fn commit_average(&mut self, units: &Amount, plan: AveragePlan) {
        // The reduced side, and any emptied lot of this currency; the other
        // side stays as it was.
        let gone = |p: &Position| {
            on_average_reduced_side(p, units)
                || (p.units.currency == units.currency && p.is_empty())
        };
        // Keeping the index in step is an AVERAGE fast path
        // (`FastPath::Average`); off, every sale rebuilds it, as before #3227.
        if !crate::fast_paths::on(FastPath::Average)
            || self.ordered_index.is_some()
            || !self.positions.is_owned()
        {
            self.positions.retain(|p| !gone(p));
            if let Some(remainder) = plan.remainder {
                self.positions.push_slot(remainder);
            }
            self.rebuild_index();
            return;
        }
        let slots: SmallVec<[usize; 8]> = self
            .positions
            .iter_slots()
            .filter(|(_, p)| gone(p))
            .map(|(i, _)| i)
            .collect();
        for slot in slots {
            self.cost_index_remove(slot);
            self.positions.remove(slot);
        }
        if let Some(remainder) = plan.remainder {
            let key = super::cost_key(&remainder);
            let slot = self.positions.push_slot(remainder);
            if let Some(key) = key
                && !self.indexless
            {
                self.scratch_record_bucket(&key);
                self.cost_index.push(key, slot);
            }
        }
        self.recompute_units_cache();
    }

    /// Collapse the cost-bearing lots of each POOL into a single
    /// weighted-average-cost lot, undated, carrying the pool's exact total
    /// cost. A pool is a commodity, a cost currency and a side (long or
    /// short). Cost-less (cash) positions are left untouched.
    ///
    /// This presents the realized balance of an AVERAGE-booked account, where
    /// the lots of one pool share one running cost. The journal keeps the
    /// real per-lot costs; only this view merges them (matching hledger's
    /// pool model). It is THE presentation of an AVERAGE account, used by
    /// every surface that shows one (#2543): `BALANCES`, `sum(position)`, the
    /// running `balance` column and `report balances`, through
    /// `rustledger_booking::present_inventory`.
    ///
    /// The cost currency is part of the pool: X held at a USD cost never pools
    /// with X at a EUR cost, there being no one average to give them. Such
    /// lots used to be left unmerged altogether, so the USD lots did not pool
    /// with one another either (#2543).
    ///
    /// The input must be REALIZED, its sales already taken by booking: the
    /// query executor replays an account's postings through the booking
    /// engine first (#2394). A negative lot is then a short and nothing else,
    /// and pooling it with the long lots is the netting AVERAGE booking does
    /// not do (#2393). This used to pool both sides, which a sum of postings
    /// needed, because there a sale is a negative lot at the pool's cost. On
    /// an account holding a long and a short that fabricated one lot nobody
    /// held: `-2 X {101}` and `3 X {102}` came out as `1 X {104}`.
    pub fn merge_average(&mut self) {
        // Keep the original order of cash, followed by pools in key order.
        let mut pools = std::collections::BTreeMap::<_, (Number, Number)>::new();
        for lot in self.positions.iter() {
            let Some(cost) = &lot.cost else { continue };
            let key = (
                lot.units.currency.clone(),
                cost.currency.clone(),
                lot.units.number.is_sign_negative(),
            );
            let (units, basis) = pools.entry(key).or_default();
            *units += &lot.units.number;
            *basis += &lot.units.number * &cost.number;
        }
        if pools.is_empty() {
            return;
        }
        self.positions.retain(|p| p.cost.is_none());
        for ((commodity, currency, _), (units, basis)) in pools {
            if units.is_zero() {
                continue;
            }
            let average = basis / &units;
            self.positions.push_slot(Position::with_cost(
                Amount::new(units, commodity),
                Cost::new(average, currency),
            ));
        }
        self.rebuild_index();
    }

    /// What `{*}` would merge, computed from `&self`.
    ///
    /// The selection half of [`Self::reduce_merge`], split out so the pool cost
    /// can be known WITHOUT building it (#2068). `reduce_merge` is the only
    /// mutating caller and it goes through here, so there is one implementation
    /// of "which lots merge and at what average" — the duplication that the
    /// plan/commit split (#2061) exists to prevent.
    ///
    /// `pool` is `None` when the matched lots carry no cost, which is
    /// `reduce_merge`'s AVERAGE fallback rather than an error.
    fn plan_merge(&self, units: &Amount) -> Result<MergePlan, BookingError> {
        // Only merge lots with opposite sign (same as other reduce methods).
        // This prevents accidentally netting long and short positions.
        //
        // And only lots held at cost (#2396): a cost-less position has no
        // basis to merge into the pool. Counted in, it diluted the average as
        // if it cost nothing (10 at 100 plus 10 cost-less units merged to 20
        // at 50) and gave those units a cost they never had. They stay as
        // they are, as `matches_cost_spec` leaves them for every other method.
        let matching: Vec<(usize, &Position)> = self
            .positions
            .iter_slots()
            .filter(|(_, p)| {
                p.units.currency == units.currency
                    && p.cost.is_some()
                    && !p.is_empty()
                    && p.units.number.is_sign_positive() != units.number.is_sign_positive()
            })
            .collect();

        if matching.is_empty() {
            return Err(BookingError::InsufficientUnits {
                currency: units.currency.clone(),
                requested: units.number.abs(),
                available: Number::ZERO,
            });
        }

        let total_units = pool_units(matching.iter().map(|(_, p)| *p));
        let reduction = units.number.abs();

        if reduction > total_units.abs() {
            return Err(BookingError::InsufficientUnits {
                currency: units.currency.clone(),
                requested: reduction,
                available: total_units.abs(),
            });
        }

        let matching_refs: Vec<&Position> = matching.iter().map(|(_, p)| *p).collect();
        let pool = weighted_average_cost(&matching_refs, total_units.clone())?
            .map(|(number, currency)| Amount::new(number, currency));

        Ok(MergePlan {
            matching_indices: matching.iter().map(|(i, _)| *i).collect(),
            total_units,
            pool,
        })
    }

    /// The per-unit pool cost `{*}` would produce here, without producing it.
    ///
    /// `Ok(None)` means there is no pool cost to compare against — cost-less
    /// lots, where `{*}` degrades to AVERAGE. Errors are the ones the reduction
    /// itself would raise (no matching lots, insufficient units); a caller
    /// checking a precondition should let the reduction report them rather than
    /// pre-empting it, so that one function keeps owning the message.
    ///
    /// Exists so `BookingEngine::apply` can verify a carried `{*}` against the
    /// cost booking recorded BEFORE the merge mutates anything (#2068).
    pub fn merged_pool_cost(&self, units: &Amount) -> Result<Option<Amount>, BookingError> {
        Ok(self.plan_merge(units)?.pool)
    }

    /// The pool an AVERAGE or `{*}` reduction of `units` draws from, summed
    /// exactly: `(units, total cost)`, each signed like the pool's lots
    /// (#2603).
    ///
    /// The pool is the one both reductions take: the lots of `units.currency`
    /// held at cost on the side the reduction faces, as AVERAGE's reduction
    /// and `{*}`'s merge select them. The average cost is total / units, a
    /// quotient the caller compares against without dividing.
    ///
    /// `None` when that side holds no lot at cost: nothing to compare against.
    #[must_use]
    pub fn reduction_pool_exact(
        &self,
        units: &Amount,
    ) -> Option<(rustledger_core::Number, rustledger_core::Number)> {
        let mut pool_units = rustledger_core::Number::from(0);
        let mut pool_total = rustledger_core::Number::from(0);
        let mut any = false;
        for p in self.positions.iter() {
            let Some(cost) = p.cost.as_ref() else {
                continue;
            };
            if p.units.currency != units.currency
                || p.is_empty()
                || p.units.number.is_sign_positive() == units.number.is_sign_positive()
            {
                continue;
            }
            any = true;
            pool_units += p.units.number.clone();
            pool_total += &p.units.number * &cost.number;
        }
        any.then_some((pool_units, pool_total))
    }

    /// Cost merge `{*}`: merge all lots of the currency into a single
    /// weighted-average-cost lot, then reduce from it.
    ///
    /// Example: 10 AAPL {150 USD} + 10 AAPL {160 USD} merged = 20 AAPL {155 USD}.
    /// Reducing 5 AAPL {*} takes 5 from the merged 20 AAPL {155 USD} lot.
    pub(super) fn reduce_merge(&mut self, units: &Amount) -> Result<BookingResult, BookingError> {
        let plan = self.plan_merge(units)?;
        let MergePlan {
            matching_indices,
            total_units,
            pool: Some(pool),
        } = plan
        else {
            // Cost-less lots: there is no pool to build (`plan_merge` says so),
            // so `{*}` degrades to AVERAGE, exactly as before the plan split.
            return self.reduce_average(units);
        };
        let reduction = units.number.abs();
        let (avg_cost, cost_currency) = (pool.number, pool.currency);
        let remaining = total_units.clone() + units.number.clone();

        let cost_basis = Some(Amount::new(&reduction * &avg_cost, cost_currency.clone()));

        // Return a single synthetic matched position representing the merged lot.
        // This prevents the booking engine from expanding the posting into multiple
        // postings (one per original lot), which would be incorrect for {*}.
        let make_avg_cost = || Cost {
            origin: None,
            number: avg_cost.clone(),
            currency: cost_currency.clone(),
            date: None,
            label: None,
        };

        let matched: MatchedLots = smallvec![Position::with_cost(
            Amount::new(-units.number.clone(), units.currency.clone()),
            make_avg_cost(),
        )];

        // Remove all matching lots of this currency
        self.positions
            .retain_slots(|slot, _| !matching_indices.contains(&slot));

        // Add back a single merged lot with the remainder
        if !remaining.is_zero() {
            self.positions.push_slot(Position::with_cost(
                Amount::new(remaining, units.currency.clone()),
                make_avg_cost(),
            ));
        }

        self.rebuild_index();

        Ok(BookingResult {
            matched,
            cost_basis,
        })
    }

    /// NONE booking: reduce without matching lots.
    pub(super) fn reduce_none(&mut self, units: &Amount) -> Result<BookingResult, BookingError> {
        // For NONE booking, we just reduce the total without caring about lots
        let total_units = self.units(&units.currency);

        // Check we have enough in the right direction
        if total_units.signum() == units.number.signum() || total_units.is_zero() {
            // This is an augmentation, not a reduction - just add it
            self.add(Position::simple(units.clone()));
            return Ok(BookingResult {
                matched: SmallVec::new(),
                cost_basis: None,
            });
        }

        let available = total_units.abs();
        let requested = units.number.abs();

        if requested > available {
            // NONE performs no booking, so shorts are always allowed —
            // matching beancount's NONE semantics and NONECorrect.tla. This
            // arm previously returned InsufficientUnits, which made the
            // outcome depend on whether zero was crossed in one step (0 → -2
            // was allowed above; +1 → -1 was rejected here). Found by the
            // TLA+ behavior-replay suite (#1686): consume everything
            // available, then carry the remainder as a negative (short)
            // simple position.
            let sign = units.number.signum();
            let short = requested - &available;
            let consumed = Amount::new(available * sign.clone(), units.currency.clone());
            let result = self.reduce_ordered_in(
                &consumed,
                &CostSpec::default(),
                LotOrder::Date,
                LotScope::Any,
                Among::ALL,
            )?;
            self.add(Position::simple(Amount::new(
                short * sign,
                units.currency.clone(),
            )));
            return Ok(result);
        }

        self.reduce_ordered_in(
            units,
            &CostSpec::default(),
            LotOrder::Date,
            LotScope::Any,
            Among::ALL,
        )
    }

    /// Reduce from a specific lot.
    pub(super) fn plan_from_lot(
        &self,
        idx: usize,
        units: &Amount,
    ) -> Result<(BookingResult, Number), BookingError> {
        let pos = &self.positions[idx];
        let available = pos.units.number.abs();
        let requested = units.number.abs();

        if requested > available {
            return Err(BookingError::InsufficientUnits {
                currency: units.currency.clone(),
                requested,
                available,
            });
        }

        let cost_basis = pos
            .cost
            .as_ref()
            .map(|c| Amount::new(&requested * &c.number, c.currency.clone()));

        // Record matched
        let (matched, _) = pos.split(requested * pos.units.number.signum());

        let new_units = &pos.units.number + &units.number;

        Ok((
            BookingResult {
                matched: smallvec![matched],
                cost_basis,
            },
            new_units,
        ))
    }

    /// The mutating half of a reduction from one lot, applying a
    /// [`Self::plan_from_lot`] result.
    ///
    /// Keeps the incremental cache maintenance the single-lot path always
    /// had: a full `rebuild_index` here would be O(lots) on the commit path
    /// that this split is meant to keep cheap.
    fn commit_from_lot(&mut self, idx: usize, units: &Amount, new_units: Number) {
        let currency = self.positions[idx].units.currency.clone();
        let new_pos = Position {
            units: Amount::new(new_units, currency.clone()),
            cost: self.positions[idx].cost.clone(),
        };
        // Drop the old classification before overwriting: a reduction can take
        // a lot through zero and flip its sign bucket.
        self.sign_index_bump(idx, -1);
        self.positions[idx] = new_pos;
        self.sign_index_bump(idx, 1);

        if let Some(stats) = self.units_cache.get_mut(&currency) {
            stats.total += &units.number;
        }

        // Remove if empty, then repair `simple_index`.
        if self.positions[idx].is_empty() {
            self.sign_index_bump(idx, -1);
            self.cost_index_remove(idx);
            self.positions.remove(idx);

            // Removing shifts every later position down one, so the stored
            // indices past `idx` are now off by one. Patch the MAP rather than
            // rescanning the positions to rebuild it.
            //
            // `simple_index` holds at most one entry per currency — cost-less
            // lots of a currency merge into a single lot — so this is O(number
            // of currencies), against O(lots) for the rescan it replaces. On
            // an investment account, where every lot carries a cost and the
            // map is EMPTY, the rescan walked the entire lot list to find
            // nothing at all; it grew 164x for 10x the input on the
            // `investment` profiling shape.
            //
            // Nothing shifted: removal leaves a tombstone, so every
            // surviving lot keeps its slot. Only the entry naming the removed
            // lot has to go. It names a lot only if that lot is cost-less.
            // Since #2396 a cost spec, even `{}`, no longer matches one, so
            // STRICT never drains one here; the clear stays because it is the
            // invariant `simple_index` needs, whoever empties the lot.
            //
            // Before tombstones this also decremented the later entries to
            // follow the shift. Keeping that now would renumber indices that
            // did not move, pointing `add`'s merge at a tombstone — which is
            // exactly what `removing_a_lot_repairs_the_index_of_a_later_cost_less_lot`
            // caught.
            self.units_cache
                .values_mut()
                .filter(|stats| stats.simple_slot == Some(idx))
                .for_each(|stats| stats.simple_slot = None);
        }
    }
}

#[cfg(test)]
mod reduction_tests {
    //! Direct unit tests for the read-only `try_reduce_*` booking paths.
    //!
    //! These pin exact cost-basis, lot selection, and guard behavior so
    //! the lot-reduction mutants surfaced by the #1309 audit are killed
    //! (the public mutating `reduce_*` path was covered indirectly, but
    //! the `try_reduce_*` preview path had no direct assertions).
    use super::{Among, LotOrder};
    use crate::{Amount, BookingMethod, Cost, CostSpec, Inventory, Position, naive_date};
    use rustledger_core::Number;
    use rustledger_core::dec;

    fn d(n: i64) -> Number {
        Number::from(n)
    }

    /// A cost-bearing lot of `units` STK at `cost` USD, dated 2024-01-`day`.
    fn lot(units: i64, cost: i64, day: u32) -> Position {
        Position::with_cost(
            Amount::new(d(units), "STK"),
            Cost::new(d(cost), "USD").with_date(naive_date(2024, 1, day).unwrap()),
        )
    }

    /// A multi-lot reduction removes what it drained, and nothing else.
    ///
    /// `commit_updates` used to `retain(|p| !p.is_empty())` over the whole
    /// inventory, so any reduction that crossed two lots also swept away every
    /// unrelated zero-unit position as a side effect. Zero-unit lots are not
    /// scrap: `Inventory::len` counts them and `currency_accounts` branches on
    /// `len() == 1`, so sweeping them changed what other surfaces reported
    /// depending on whether a reduction happened to be multi-lot.
    #[test]
    fn a_multi_lot_reduction_leaves_unrelated_empty_lots_alone() {
        let mut inv = mk([lot(10, 100, 1), lot(10, 200, 2)]);
        // An unrelated zero-unit position in another commodity. Netted to
        // zero rather than added as zero: `add` drops a zero-unit position
        // outright, so the only way one exists is a cost-less lot merging
        // through zero — which is exactly the case `Inventory::len`'s contract
        // is about.
        inv.add(Position::simple(Amount::new(d(5), "ZERO")));
        inv.add(Position::simple(Amount::new(d(-5), "ZERO")));
        let before = inv.len();

        // Cross both STK lots, draining the first.
        inv.reduce(
            &Amount::new(d(-15), "STK"),
            Some(&CostSpec::default()),
            BookingMethod::Fifo,
        )
        .expect("15 of 20 units are there");

        assert_eq!(
            inv.len(),
            before - 1,
            "exactly the drained lot should be gone: the untouched zero-unit \
             position is not this reduction's business",
        );
    }

    /// Insufficiency outranks overflow, as it did before the walk was made lazy.
    #[test]
    fn insufficient_units_are_reported_even_when_the_basis_would_overflow() {
        // A lot whose cost basis cannot be represented, and a reduction asking
        // for more units than exist.
        let huge = Number::MAX / d(2);
        let mut inv = Inventory::new();
        inv.add(Position::with_cost(
            Amount::new(d(10), "STK"),
            Cost::new(huge, "USD").with_date(naive_date(2024, 1, 1).unwrap()),
        ));

        let err = inv
            .plan_ordered(
                &Amount::new(d(-99), "STK"),
                &CostSpec::default(),
                LotOrder::Date,
                Among::ALL,
            )
            .expect_err("99 units are not there");
        assert!(
            matches!(err, crate::BookingError::InsufficientUnits { .. }),
            "the shortfall is the actionable error, not the arithmetic it would \
             have done on the way: {err:?}",
        );
    }

    /// HIFO takes costed lots before cost-less ones.
    ///
    /// A cost-less lot has no cost to compare, and an empty cost spec matches
    /// it, so it is a candidate. The scan this replaced counted it as zero
    /// before reversing, which put it last; ordering on `Option<Number>`
    /// would put it FIRST, because `None` sorts before `Some`. Same lots,
    /// opposite lot chosen.
    #[test]
    fn hifo_takes_costed_lots_before_costless_ones() {
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(d(10), "STK")));
        inv.add(lot(10, 100, 1));

        let result = inv
            .reduce(
                &Amount::new(d(-5), "STK"),
                Some(&CostSpec::default()),
                BookingMethod::Hifo,
            )
            .expect("5 of 20 units are there");

        assert_eq!(
            result.matched[0].cost.as_ref().map(|c| c.number.clone()),
            Some(d(100)),
            "the 100 USD lot outranks the cost-less one",
        );
        assert_eq!(
            result.cost_basis.map(|b| b.number),
            Some(d(500)),
            "and the basis comes from it",
        );
    }

    /// The ordered index selects exactly what the scan selects (#2083).
    ///
    /// `plan_ordered` used to sort every matching lot on every call; it now
    /// walks a maintained (date, slot) index and stops once the reduction is
    /// covered. That is only sound if the index reproduces the scan's order
    /// exactly — including the stable-sort tiebreak, `None` dates sorting
    /// first, and lots added out of date order — so this runs both paths over
    /// the same inventory and compares.
    ///
    /// Clearing `ordered_index` is what forces the scan: an empty index is
    /// how a shared snapshot looks, and the fallback exists for exactly that.
    ///
    /// What this does NOT check is whether the ORDER is the right one. Both
    /// sides call `order_key`, so reversing it moves them together and this
    /// test stays green — verified by mutating it. The orderings themselves
    /// are pinned by the method tests (`test_hifo_reduces_highest_cost_first`,
    /// `test_fifo_respects_dates` and their neighbors), which is the division
    /// of labor: those say what order a method takes lots in, this says the
    /// index reproduces whatever that order is.
    #[test]
    fn the_ordered_index_selects_what_the_scan_selects() {
        // Deliberately awkward: out-of-order dates, a duplicate date, a
        // date-less lot, a second currency, and a cost-less lot.
        let mut inv = Inventory::new();
        for lot in [
            lot(10, 100, 5),
            lot(10, 101, 2),
            lot(10, 102, 9),
            lot(10, 103, 2),
            Position::with_cost(Amount::new(d(10), "STK"), Cost::new(d(104), "USD")),
            Position::with_cost(Amount::new(d(10), "OTH"), Cost::new(d(105), "USD")),
            Position::simple(Amount::new(d(10), "STK")),
        ] {
            inv.add(lot);
        }

        let specs = [
            CostSpec::default(),
            CostSpec {
                number: Some(crate::CostNumber::PerUnit { value: d(101) }),
                currency: Some("USD".into()),
                ..CostSpec::default()
            },
            CostSpec {
                date: Some(naive_date(2024, 1, 2).unwrap()),
                ..CostSpec::default()
            },
        ];

        for order in [
            LotOrder::Date,
            // LIFO's ordering. It used to be `(Date, reverse: true)`; the
            // direction moved into the key so the slot tiebreak stops being
            // reversed with it (#2115).
            LotOrder::DateDescending,
            // HIFO: the cost ordering added in #2091. Its tiebreak has to match
            // the `sort_by_key(Reverse(cost))` it replaced — stable, so equal
            // costs stayed in ascending slot order.
            LotOrder::CostDescending,
        ] {
            for spec in &specs {
                {
                    for take in [1i64, 15, 45] {
                        let units = Amount::new(d(-take), "STK");

                        // Build it explicitly: `reduce` is what normally triggers
                        // the build, and calling `plan_ordered` directly would
                        // otherwise leave the index empty and compare the scan
                        // against itself. That vacuous version of this test passed
                        // against a deliberately reversed tiebreak.
                        let mut indexing = inv.clone();
                        indexing.build_ordered_index(order);
                        assert!(
                            indexing.ordered_index.is_some(),
                            "the fixture must produce an index, or this test compares \
                         the scan against itself",
                        );
                        let indexed = indexing.plan_ordered(&units, spec, order, Among::ALL);

                        let mut scanning = inv.clone();
                        scanning.ordered_index = None;
                        let scanned = scanning.plan_ordered(&units, spec, order, Among::ALL);

                        match (indexed, scanned) {
                            (Ok((a_result, a_updates)), Ok((b_result, b_updates))) => {
                                assert_eq!(
                                    a_updates, b_updates,
                                    "index and scan chose different lots for {spec:?} \
                                 take={take}",
                                );
                                assert_eq!(
                                    a_result.cost_basis, b_result.cost_basis,
                                    "index and scan disagree on cost basis for {spec:?} \
                                 take={take}",
                                );
                            }
                            (Err(a), Err(b)) => assert_eq!(
                                a.to_string(),
                                b.to_string(),
                                "index and scan report different errors for {spec:?} \
                             take={take}",
                            ),
                            (a, b) => panic!(
                                "index and scan disagree on success for {spec:?} \
                             order={order:?} take={take}: {a:?} vs {b:?}"
                            ),
                        }
                    }
                }
            }
        }
    }

    fn mk(lots: impl IntoIterator<Item = Position>) -> Inventory {
        let mut i = Inventory::new();
        for l in lots {
            i.add(l);
        }
        i
    }

    fn sell_stk(n: i64) -> Amount {
        Amount::new(d(-n), "STK")
    }

    /// A 3-unit lot bought for 500: per-unit 500/3, which `Decimal` rounds.
    fn total_lot(units: i64, total: i64) -> (Position, Number) {
        let per_unit = d(total) / d(units.abs());
        (
            Position::with_cost(
                Amount::new(d(units), "STK"),
                Cost::new(per_unit.clone(), "USD").with_date(naive_date(2024, 1, 1).unwrap()),
            ),
            d(total) * d(units.signum()),
        )
    }

    fn inv_with_total(units: i64, total: i64) -> Inventory {
        let (lot, exact) = total_lot(units, total);
        let mut i = Inventory::new();
        i.add_with_total(lot, Some(exact))
            .expect("fixture fits in Number");
        i
    }

    fn basis_of(r: &super::BookingResult) -> Number {
        r.cost_basis
            .as_ref()
            .expect("a costed match")
            .number
            .clone()
    }

    /// A lot bought as `{{500 USD}}` and sold whole takes 500, not `3 ×
    /// 166.66…67` (#2425), under every method that can take it.
    #[test]
    fn a_whole_total_cost_lot_is_sold_at_its_total() {
        for method in [
            BookingMethod::Fifo,
            BookingMethod::Lifo,
            BookingMethod::Hifo,
            BookingMethod::Strict,
            BookingMethod::StrictWithSize,
            BookingMethod::Average,
        ] {
            let mut i = inv_with_total(3, 500);
            let r = i
                .reduce(&sell_stk(3), Some(&CostSpec::default()), method)
                .unwrap();
            assert_eq!(basis_of(&r), d(500), "{method:?}");
        }
        // The fractional unit cost reproduces the full total exactly.
        assert_eq!(d(3) * (d(500) / d(3)), d(500));
    }

    /// Sold down, a lot's sales add up to exactly what it cost: a partial
    /// sale takes `units × per-unit`, fitted to the total, and the lot keeps
    /// the rest, which the sale that empties it takes (#2425).
    #[test]
    fn a_lot_sold_down_takes_exactly_its_total() {
        let per_unit = d(500) / d(3);
        let mut i = inv_with_total(3, 500);
        let spec = CostSpec::default();
        let first = i
            .reduce(&sell_stk(1), Some(&spec), BookingMethod::Fifo)
            .unwrap();
        // At the per-unit cost, fitted to the three-digit total: 25 decimals.
        assert_eq!(basis_of(&first), per_unit);
        let rest = i
            .reduce(&sell_stk(2), Some(&spec), BookingMethod::Fifo)
            .unwrap();
        assert_eq!(basis_of(&rest), d(500) - basis_of(&first));
        assert_eq!(basis_of(&first) + basis_of(&rest), d(500));
        assert!(i.is_empty());
    }

    /// Sold down in takes of any size, the lot realizes exactly its total:
    /// 19 units bought for 55505, sold in several ways.
    #[test]
    fn any_sell_down_realizes_exactly_the_total() {
        // `1 + 1 + 17` is the hard one: 55505 less one sale at the per-unit
        // cost needs 30 digits, unless the partial basis is fitted to the
        // total (`fit_to_total`).
        for takes in [vec![18, 1], vec![16, 2, 1], vec![1, 1, 17], vec![9, 9, 1]] {
            let mut i = inv_with_total(19, 55505);
            let mut sum = Number::ZERO;
            for &take in &takes {
                let r = i
                    .reduce(
                        &sell_stk(take),
                        Some(&CostSpec::default()),
                        BookingMethod::Fifo,
                    )
                    .unwrap();
                sum += basis_of(&r);
            }
            assert_eq!(sum, d(55505), "{takes:?}");
        }
    }

    /// A negative cost (E4005, but still booked) keeps its sign: the basis
    /// of a sale is signed like the per-unit cost, as `take × per-unit` is,
    /// so selling the whole lot takes -500, not +500 (which flipped the gain).
    /// Whole and partial, lot and pool.
    #[test]
    fn a_negative_cost_lot_keeps_its_sign() {
        let per_unit = d(-500) / d(3);
        let negative_lot = || {
            let mut i = Inventory::new();
            i.add_with_total(
                Position::with_cost(
                    Amount::new(d(3), "STK"),
                    Cost::new(per_unit.clone(), "USD").with_date(naive_date(2024, 1, 1).unwrap()),
                ),
                Some(d(-500)),
            )
            .unwrap();
            i
        };
        let spec = CostSpec::default();
        for method in [BookingMethod::Fifo, BookingMethod::Average] {
            let whole = negative_lot()
                .reduce(&sell_stk(3), Some(&spec), method)
                .unwrap();
            assert_eq!(basis_of(&whole), d(-500), "{method:?} whole");

            let mut i = negative_lot();
            let a = i.reduce(&sell_stk(1), Some(&spec), method).unwrap();
            let b = i.reduce(&sell_stk(2), Some(&spec), method).unwrap();
            assert!(basis_of(&a).is_sign_negative(), "{method:?} partial");
            assert_eq!(basis_of(&a) + basis_of(&b), d(-500), "{method:?} sold down");
        }
    }

    /// An AVERAGE sale on an inventory an ordered method already reduced
    /// keeps that method's ordered index in step: `commit_average` takes its
    /// rebuilding branch there, and the FIFO sale after it finds exactly the
    /// pool's remainder. On an index left without the remainder, that sale
    /// found only the short lot, which a sale does not take, and failed.
    #[test]
    fn an_average_sale_after_a_fifo_sale_keeps_the_ordered_index() {
        let spec = CostSpec::default();
        // A short lot on the other side keeps the currency in the index after
        // the pool's lots leave it.
        let mut i = mk([lot(2, 10, 1), lot(2, 30, 2), lot(-1, 50, 3)]);
        // Builds the date-ordered index; takes 1 of the 10 USD lot.
        let first = i
            .reduce(&sell_stk(1), Some(&spec), BookingMethod::Fifo)
            .unwrap();
        assert_eq!(basis_of(&first), d(10));
        // Pools the 3 long units left (70 USD) and leaves 2 at the average
        // cost; the short lot is not touched.
        let average = i
            .reduce(&sell_stk(1), Some(&spec), BookingMethod::Average)
            .unwrap();
        assert_eq!(i.len(), 2, "the pool's lots became one remainder");
        // Takes the remainder, whatever is left of the pool's 70 USD.
        let last = i
            .reduce(&sell_stk(2), Some(&spec), BookingMethod::Fifo)
            .unwrap();
        assert_eq!(basis_of(&average) + basis_of(&last), d(70));
        assert_eq!(i.len(), 1, "only the short lot is left: {i:?}");
        assert_eq!(i.units("STK"), d(-1));
    }

    /// The remainder an AVERAGE sale leaves is in the cost index, as every
    /// lot is: a lot bought later at exactly its cost merges into it (#2118)
    /// rather than standing beside it. `commit_average` pushes the remainder
    /// into the index itself instead of rebuilding it; a debug build also
    /// compares the index with a rebuilt one, a release build only has this.
    #[test]
    fn an_average_sales_remainder_merges_with_a_lot_at_its_cost() {
        let undated = |units: i64, cost: i64| {
            Position::with_cost(Amount::new(d(units), "STK"), Cost::new(d(cost), "USD"))
        };
        let mut i = mk([undated(1, 10), undated(1, 30)]);
        i.reduce(
            &sell_stk(1),
            Some(&CostSpec::default()),
            BookingMethod::Average,
        )
        .unwrap();
        // One unit left at the average, 20 USD; buy another at 20 USD.
        i.add(undated(1, 20));
        assert_eq!(i.len(), 1, "one lot of 2 STK at 20 USD: {i:?}");
        assert_eq!(i.units("STK"), d(2));
    }

    /// A short lot's total is signed like its units, and covering it takes
    /// the total as a magnitude.
    #[test]
    fn covering_a_whole_short_total_lot_takes_its_total() {
        let mut i = inv_with_total(-3, 500);
        let r = i
            .reduce(
                &Amount::new(d(3), "STK"),
                Some(&CostSpec::default()),
                BookingMethod::Fifo,
            )
            .unwrap();
        assert_eq!(basis_of(&r), d(500));
    }

    /// Identical lots merge (#2118), and so do their totals.
    #[test]
    fn merged_identical_lots_keep_their_combined_total() {
        let mut i = inv_with_total(3, 500);
        let (lot, exact) = total_lot(3, 500);
        i.add_with_total(lot, Some(exact)).unwrap();
        assert_eq!(i.len(), 1, "the two lots are one position");
        let r = i
            .reduce(
                &sell_stk(6),
                Some(&CostSpec::default()),
                BookingMethod::Fifo,
            )
            .unwrap();
        assert_eq!(basis_of(&r), d(1000));
    }

    /// A total is kept even when `units × per-unit` rounds to it:
    /// `19 × 2921.3157…895` rounds to exactly 55505, yet 18 and 1 sold
    /// separately must still add up to it.
    #[test]
    fn a_total_is_kept_even_when_the_rounded_product_matches_it() {
        assert_eq!(
            d(19) * (d(55505) / d(19)),
            d(55505),
            "the fixture's premise"
        );
        let mut i = inv_with_total(19, 55505);
        let spec = CostSpec::default();
        let a = i
            .reduce(&sell_stk(18), Some(&spec), BookingMethod::Fifo)
            .unwrap();
        let b = i
            .reduce(&sell_stk(1), Some(&spec), BookingMethod::Fifo)
            .unwrap();
        assert_eq!(basis_of(&a) + basis_of(&b), d(55505));
    }

    /// A rolled-back reduction restores the lot's total with its units, so
    /// a later sale of the whole lot still takes it exactly.
    #[test]
    fn a_rollback_restores_a_lots_total() {
        let mut i = inv_with_total(3, 500);
        i.begin_undo();
        i.reduce(
            &sell_stk(1),
            Some(&CostSpec::default()),
            BookingMethod::Fifo,
        )
        .unwrap();
        i.rollback_undo();
        let r = i
            .reduce(
                &sell_stk(3),
                Some(&CostSpec::default()),
                BookingMethod::Fifo,
            )
            .unwrap();
        assert_eq!(basis_of(&r), d(500));
    }

    /// A pool holding a total-cost lot, sold down, long and short, under
    /// AVERAGE and `{*}`: the partial sale is at the average, the remainder
    /// keeps the rest of the pool's cost, and the last sale takes it (#2425).
    /// 3 for 500 and 4 at 200 pool at 1300/7, which does not terminate.
    #[test]
    fn a_pool_sold_down_takes_exactly_its_total() {
        for sign in [1, -1] {
            for (method, spec) in [
                (BookingMethod::Average, CostSpec::default()),
                (BookingMethod::Fifo, CostSpec::default().with_merge()),
            ] {
                let mut i = inv_with_total(3 * sign, 500);
                i.add(lot(4 * sign, 200, 2));
                let take = |n: i64| Amount::new(d(-n * sign), "STK");
                let a = i.reduce(&take(1), Some(&spec), method).unwrap();
                let b = i.reduce(&take(6), Some(&spec), method).unwrap();
                assert_eq!(
                    basis_of(&a) + basis_of(&b),
                    d(1300),
                    "{method:?} sign {sign}"
                );
                assert!(i.is_empty(), "{method:?} sign {sign}");
            }
        }
    }

    /// An exact-total lot merging into an identical plain lot keeps the
    /// combined total: the plain side counts at `units × per-unit`. 7 for
    /// 1300 twice over, once without its total: `7 × per-unit + 1300`, which
    /// is not `14 × per-unit`.
    #[test]
    fn an_exact_lot_merged_into_a_plain_one_keeps_its_total() {
        let (lot, exact) = total_lot(7, 1300);
        let per_unit = lot.cost.as_ref().unwrap().number.clone();
        let expected = d(7) * per_unit.clone() + d(1300);
        assert_eq!(expected, d(14) * per_unit);
        let mut i = Inventory::new();
        i.add(lot.clone());
        i.add_with_total(lot, Some(exact)).unwrap();
        let r = i
            .reduce(
                &sell_stk(14),
                Some(&CostSpec::default()),
                BookingMethod::Fifo,
            )
            .unwrap();
        assert_eq!(basis_of(&r), expected);
    }

    /// `merge_average` carries the lots' exact totals onto the merged lot, and
    /// only this currency's costed lots: a sale of the merged lot takes it.
    #[test]
    fn merge_average_keeps_the_pools_exact_total() {
        let mut i = inv_with_total(3, 500);
        i.add(lot(4, 200, 2));
        i.add(Position::with_cost(
            Amount::new(d(5), "OTH"),
            Cost::new(d(7), "USD"),
        ));
        i.merge_average();
        let r = i
            .reduce(
                &sell_stk(7),
                Some(&CostSpec::default()),
                BookingMethod::Fifo,
            )
            .unwrap();
        assert_eq!(basis_of(&r), d(1300));
    }

    /// Selling a whole pool takes what its lots cost, not the rounded
    /// average times the units (#2417): 1 at 100 and 2 at 200 cost 500,
    /// where `3 × 166.66…67` is 500.00…01. A partial sale still takes the
    /// average, the only figure there is.
    #[test]
    fn a_whole_pool_sale_takes_the_lots_exact_cost() {
        let pool = || {
            let mut i = Inventory::new();
            i.add(lot(1, 100, 1));
            i.add(lot(2, 200, 2));
            i
        };
        for (method, spec) in [
            (BookingMethod::Average, CostSpec::default()),
            (BookingMethod::Fifo, CostSpec::default().with_merge()),
        ] {
            let whole = pool().reduce(&sell_stk(3), Some(&spec), method).unwrap();
            assert_eq!(
                whole.cost_basis.unwrap().number,
                d(500),
                "{method:?}: whole pool"
            );

            let part = pool().reduce(&sell_stk(2), Some(&spec), method).unwrap();
            let average = d(500) / d(3);
            // At the average, fitted to the pool's three-digit total so the
            // remainder stays exact (#2425): 25 decimals.
            assert_eq!(
                part.cost_basis.unwrap().number,
                d(2) * average,
                "{method:?}: a partial sale is priced at the average"
            );
        }
    }

    /// A multi-lot sale can have a basis larger than the compact representation.
    #[test]
    fn wide_multi_lot_reduction_preserves_basis() {
        let huge = Number::MAX / Number::from(3) * Number::from(2);
        let mut inv = Inventory::new();
        for day in 1..=2 {
            let mut cost = Cost::new(huge.clone(), "USD");
            cost.date = naive_date(2024, 1, day);
            inv.add(Position::with_cost(Amount::new(Number::ONE, "AAPL"), cost));
        }
        let before: Vec<Position> = inv.positions().cloned().collect();
        assert_eq!(before.len(), 2, "fixture must hold two distinct lots");

        let sale = inv
            .reduce(
                &Amount::new(Number::from(-2), "AAPL"),
                Some(&CostSpec::default()),
                BookingMethod::Fifo,
            )
            .unwrap();
        assert_eq!(sale.cost_basis.unwrap().number, huge * 2);
        assert!(inv.is_empty());
    }

    fn try_reduce(inv: &Inventory, units: &Amount, method: BookingMethod) -> super::BookingResult {
        inv.try_reduce(units, Some(&CostSpec::default()), method)
            .expect("reduction should succeed")
    }

    fn basis(r: &super::BookingResult) -> Number {
        r.cost_basis
            .as_ref()
            .expect("cost basis present")
            .number
            .clone()
    }

    // ---- FIFO / LIFO ordered ------------------------------------------

    #[test]
    fn fifo_partial_multilot_cost_basis_and_order() {
        // 10 @ $100 (older), 10 @ $200 (newer); sell 15.
        let inv = mk([lot(10, 100, 1), lot(10, 200, 2)]);
        let r = try_reduce(&inv, &sell_stk(15), BookingMethod::Fifo);
        // FIFO: 10@100 + 5@200 = 1000 + 1000 = 2000.
        assert_eq!(basis(&r), dec!(2000));
        assert_eq!(r.matched.len(), 2);
        assert_eq!(r.matched[0].units.number.abs(), dec!(10));
        assert_eq!(r.matched[0].cost.as_ref().unwrap().number, dec!(100));
        assert_eq!(r.matched[1].units.number.abs(), dec!(5));
        assert_eq!(r.matched[1].cost.as_ref().unwrap().number, dec!(200));
    }

    #[test]
    fn lifo_takes_newest_lot_first() {
        let inv = mk([lot(10, 100, 1), lot(10, 200, 2)]);
        let r = try_reduce(&inv, &sell_stk(15), BookingMethod::Lifo);
        // LIFO: 10@200 + 5@100 = 2000 + 500 = 2500 (distinguishes the
        // `DateDescending` ordering from FIFO's 2000).
        assert_eq!(basis(&r), dec!(2500));
        assert_eq!(r.matched[0].cost.as_ref().unwrap().number, dec!(200));
    }

    /// Every ordered method breaks a tie the same way: the lot that appears
    /// FIRST in the file wins.
    ///
    /// This is the property a reversed walk silently broke. LIFO used to take
    /// the LAST of two same-date lots while FIFO and HIFO took the first,
    /// because `candidates.iter().rev()` reversed the slot tiebreak along with
    /// the sort key (#2115). Nothing caught it: the tiebreak is invisible to
    /// any assertion on units or total basis, so `test_hifo_with_tie_breaking`
    /// — whose whole subject is this — passed with the tiebreak reversed at
    /// every sort site, because all of its lots share one cost.
    ///
    /// Each case below ties on the key its OWN method sorts by, so the primary
    /// key cannot decide the outcome and only the tiebreak can. Asserting on
    /// the identity of the consumed lot rather than on its value is the point:
    /// consuming the wrong lot at the same total is exactly the failure that
    /// hides from a basis assertion.
    #[test]
    fn ordered_methods_break_ties_on_insertion_order() {
        // Same date, two costs. FIFO and LIFO both sort on date, so neither
        // can separate these by its primary key.
        for method in [BookingMethod::Fifo, BookingMethod::Lifo] {
            let inv = mk([lot(1, 10, 3), lot(1, 12, 3)]);
            let r = try_reduce(&inv, &sell_stk(1), method);
            assert_eq!(
                r.matched[0].cost.as_ref().unwrap().number,
                dec!(10),
                "{method:?} must consume the FIRST of two same-date lots, not the last",
            );
        }

        // Same cost, two dates. HIFO sorts on cost, so its primary key cannot
        // separate these.
        let inv = mk([lot(1, 11, 3), lot(1, 11, 4)]);
        let r = try_reduce(&inv, &sell_stk(1), BookingMethod::Hifo);
        assert_eq!(
            r.matched[0].cost.as_ref().unwrap().date,
            Some(naive_date(2024, 1, 3).unwrap()),
            "HIFO must consume the FIRST of two same-cost lots, not the last",
        );
    }

    /// A date-less lot is consumed LAST under LIFO, not first.
    ///
    /// `DateDescending` holds `Reverse<Option<NaiveDate>>`, so `None` — which
    /// normally sorts before every `Some` — lands at the END. That is where
    /// the reversed walk it replaced left date-less lots, so this is the half
    /// of the #2115 change that must NOT move.
    ///
    /// The distinction is one layer of nesting: `Option<Reverse<NaiveDate>>`
    /// is equally plausible to write and puts date-less lots FIRST. No other
    /// test separates the two. `the_ordered_index_selects_what_the_scan_selects`
    /// calls `order_key` on both sides, so it moves with any change to the
    /// key, and every other LIFO test uses dated lots only.
    #[test]
    fn lifo_takes_the_date_less_lot_last() {
        let mut inv = Inventory::new();
        // Date-less first in the file, so slot order alone would take it first
        // and cannot be what produces the expected answer.
        inv.add(Position::with_cost(
            Amount::new(d(10), "STK"),
            Cost::new(d(100), "USD"),
        ));
        inv.add(lot(10, 200, 1));

        let r = try_reduce(&inv, &sell_stk(15), BookingMethod::Lifo);
        assert_eq!(
            r.matched[0].cost.as_ref().unwrap().number,
            dec!(200),
            "LIFO must reach the DATED lot before the date-less one",
        );
        // 10 @200 then 5 @100 = 2500. Date-less-first would be 2000.
        assert_eq!(basis(&r), dec!(2500));
    }

    /// A lot acquired AFTER the index exists lands in LIFO order too.
    ///
    /// `ordered_index` is built on the first ordered reduction and then
    /// maintained by `ordered_index_insert` on every later `add`. Those are
    /// two different code paths and only the first one was covered:
    /// `the_ordered_index_selects_what_the_scan_selects` calls
    /// `build_ordered_index` directly, so it never exercises an incremental
    /// insert at all.
    ///
    /// The distinction matters most for `DateDescending`, where a newly
    /// acquired lot is the NEWEST and therefore belongs at the FRONT — the
    /// opposite end from where every ascending order puts it. An insert that
    /// appended would be invisible to FIFO and wrong for LIFO.
    #[test]
    fn lifo_orders_a_lot_added_after_the_index_was_built() {
        let mut inv = mk([lot(10, 100, 1), lot(10, 200, 2)]);

        // Forces the index to exist; 20 held, take 5 off the newest (day 2).
        let first = inv
            .reduce(&sell_stk(5), None, BookingMethod::Lifo)
            .expect("15 units remain");
        assert_eq!(first.matched[0].cost.as_ref().unwrap().number, dec!(200));

        // Acquired last, so LIFO must reach it FIRST — and it has to travel
        // to the front of a descending index to get there.
        inv.add(lot(10, 300, 3));

        let r = inv
            .reduce(&sell_stk(10), None, BookingMethod::Lifo)
            .expect("25 units remain");
        assert_eq!(
            r.matched[0].cost.as_ref().unwrap().number,
            dec!(300),
            "a lot added after the index was built must still sort newest-first",
        );
        assert_eq!(basis(&r), dec!(3000));
    }

    /// Reordering INTERCHANGEABLE acquisitions does not change what is
    /// consumed.
    ///
    /// Two lots agreeing on commodity, cost, cost currency, date and label are
    /// interchangeable: no recorded attribute separates them, so `add` stores
    /// them as ONE position. That is what makes the outcome independent of the
    /// order they happen to be written in, and it is why a cost basis no
    /// longer depends on an editing accident (#2118).
    ///
    /// Before this rule, `A B C` and `A C B` disagreed by 50 USD of remaining
    /// basis on exactly these fixtures.
    ///
    /// Both code paths are exercised deliberately. `try_reduce` on a fresh
    /// inventory sorts a scanned list; a reduction after the index exists
    /// places later acquisitions through `ordered_index_insert`.
    #[test]
    fn interchangeable_lots_consume_independently_of_write_order() {
        let a = || lot(10, 10, 2);
        let b = || lot(10, 20, 2);
        let c = || lot(10, 10, 2);

        // A and C merge, so any ledger writing B after the first acquisition
        // holds the same two positions and consumes identically.
        let consumed = |lots: [Position; 3]| -> Vec<(Number, Number)> {
            let inv = mk(lots);
            assert_eq!(inv.len(), 2, "A and C are interchangeable: one position");
            try_reduce(&inv, &sell_stk(15), BookingMethod::Fifo)
                .matched
                .iter()
                .map(|m| {
                    (
                        m.cost.as_ref().unwrap().number.clone(),
                        m.units.number.abs(),
                    )
                })
                .collect()
        };

        let after_first = [
            ("A B C", consumed([a(), b(), c()])),
            ("A C B", consumed([a(), c(), b()])),
            ("C A B", consumed([c(), a(), b()])),
            ("C B A", consumed([c(), b(), a()])),
        ];
        for (name, got) in &after_first {
            assert_eq!(
                got,
                &vec![(dec!(10), dec!(15))],
                "{name}: 15 units all come from the merged 10.00 position",
            );
        }

        // The same property through the MAINTAINED INDEX rather than the scan.
        let via_index = |lots: [Position; 3]| -> Vec<Number> {
            let mut inv = mk([lots[0].clone()]);
            inv.reduce(&sell_stk(1), None, BookingMethod::Fifo)
                .expect("one unit is there");
            for l in &lots[1..] {
                inv.add(l.clone());
            }
            inv.reduce(&sell_stk(14), None, BookingMethod::Fifo)
                .expect("29 units remain")
                .matched
                .iter()
                .map(|m| m.cost.as_ref().unwrap().number.clone())
                .collect()
        };
        assert_eq!(
            via_index([a(), b(), c()]),
            via_index([a(), c(), b()]),
            "the maintained index must order merged lots the same way the scan does",
        );

        // B written FIRST is distinguishable and legitimately differs: it is
        // not interchangeable with either of the others.
        for (name, lots) in [("B A C", [b(), a(), c()]), ("B C A", [b(), c(), a()])] {
            let inv = mk(lots);
            let got: Vec<Number> = try_reduce(&inv, &sell_stk(15), BookingMethod::Fifo)
                .matched
                .iter()
                .map(|m| m.cost.as_ref().unwrap().number.clone())
                .collect();
            assert_eq!(
                got,
                vec![dec!(20), dec!(10)],
                "{name}: B first must be consumed first, got {got:?}",
            );
        }
    }

    #[test]
    fn fifo_single_lot_partial_cost_basis() {
        let inv = mk([lot(10, 100, 1)]);
        let r = try_reduce(&inv, &sell_stk(3), BookingMethod::Fifo);
        assert_eq!(basis(&r), dec!(300)); // 3 * 100
    }

    // ---- HIFO ---------------------------------------------------------

    #[test]
    fn hifo_takes_highest_cost_lot_first() {
        // costs 100, 300, 200 → HIFO order 300, 200, 100.
        let inv = mk([lot(10, 100, 1), lot(10, 300, 2), lot(10, 200, 3)]);
        let r = try_reduce(&inv, &sell_stk(15), BookingMethod::Hifo);
        // 10@300 + 5@200 = 3000 + 1000 = 4000.
        assert_eq!(basis(&r), dec!(4000));
        assert_eq!(r.matched[0].cost.as_ref().unwrap().number, dec!(300));
        assert_eq!(r.matched[1].cost.as_ref().unwrap().number, dec!(200));
    }

    // ---- AVERAGE ------------------------------------------------------

    #[test]
    fn average_cost_basis_partial() {
        // 10 @ $100, 30 @ $200 → 40 units, $7000 total, avg $175.
        let inv = mk([lot(10, 100, 1), lot(30, 200, 2)]);
        let r = try_reduce(&inv, &sell_stk(20), BookingMethod::Average);
        assert_eq!(basis(&r), dec!(3500)); // 20 * 175
    }

    #[test]
    fn average_reduce_exact_total_succeeds() {
        // Reducing exactly the held quantity must succeed (kills
        // `reduction > total` → `>=`/`==`).
        let inv = mk([lot(10, 100, 1), lot(30, 200, 2)]);
        let r = try_reduce(&inv, &sell_stk(40), BookingMethod::Average);
        assert_eq!(basis(&r), dec!(7000)); // 40 * 175
    }

    #[test]
    fn average_over_reduction_errors() {
        // Reducing more than held must error (kills `>` → `<`).
        let inv = mk([lot(10, 100, 1)]);
        let err = inv
            .try_reduce(
                &sell_stk(20),
                Some(&CostSpec::default()),
                BookingMethod::Average,
            )
            .unwrap_err();
        assert!(matches!(err, super::BookingError::InsufficientUnits { .. }));
    }

    // ---- Filter isolation (currency / sign) ---------------------------
    // One fixture per method: an unrelated OTH lot plus the real STK lot.
    // A correct reducer touches ONLY the real STK lot; the currency `==`
    // and the `&&` connecting it would pull OTH in (or drop the real
    // one), changing the basis. (A zero-units "empty" lot is intentionally
    // NOT added here: `Inventory::add` drops empty positions on insert, so
    // the `!is_empty()` filter clause is unreachable for add-built
    // inventories and can't be exercised this way.)

    fn isolation_inv() -> Inventory {
        let mut i = Inventory::new();
        i.add(Position::with_cost(
            Amount::new(dec!(10), "OTH"), // different currency: must be ignored
            Cost::new(dec!(888), "USD").with_date(naive_date(2024, 1, 1).unwrap()),
        ));
        i.add(lot(10, 100, 2)); // the real STK lot
        i
    }

    fn assert_isolated(method: BookingMethod) {
        let inv = isolation_inv();
        let r = try_reduce(&inv, &sell_stk(5), method);
        assert_eq!(
            basis(&r),
            dec!(500),
            "must reduce only the real STK lot (5 * 100)"
        );
        assert!(
            r.matched.iter().all(|p| p.units.currency.as_ref() == "STK"),
            "no non-STK lot should be matched"
        );
    }

    #[test]
    fn fifo_filters_currency() {
        assert_isolated(BookingMethod::Fifo);
    }

    #[test]
    fn hifo_filters_currency() {
        assert_isolated(BookingMethod::Hifo);
    }

    #[test]
    fn strict_filters_currency() {
        assert_isolated(BookingMethod::Strict);
    }

    #[test]
    fn average_filters_currency() {
        // average filters by currency + non-empty (no cost-spec / sign filter).
        let inv = isolation_inv();
        let r = try_reduce(&inv, &sell_stk(5), BookingMethod::Average);
        // Only the STK lot participates: 10 units @ $100 → avg $100 → 5 * 100.
        assert_eq!(basis(&r), dec!(500));
    }

    // ---- Sign guard ---------------------------------------------------

    #[test]
    fn does_not_match_same_sign_lot() {
        // A short (negative) STK lot must NOT satisfy a sell (negative
        // units): same sign. Only the long lot is reducible. Kills the
        // `signum() != signum()` → `==` mutant (== would match the short
        // lot or nothing).
        let mut i = Inventory::new();
        i.add(lot(-10, 50, 1)); // short lot, same sign as a sell
        i.add(lot(10, 100, 2)); // long lot
        let r = try_reduce(&i, &sell_stk(5), BookingMethod::Fifo);
        assert_eq!(basis(&r), dec!(500)); // 5 * 100 from the long lot only
        assert!(r.matched.iter().all(|p| p.units.number.is_sign_positive()));
    }

    #[test]
    fn strict_rejects_when_only_same_sign_lot_present() {
        // STRICT against an inventory holding ONLY a same-sign (short)
        // lot must return NoMatchingLot — the single reducible lot fails
        // `can_reduce`, leaving zero matches. This pins all three `&&`
        // connectors in `try_reduce_strict`'s filter: each `&& -> ||`
        // mutant wrongly admits the short lot (currency==STK or the
        // always-true `matches_cost_spec` on the default spec satisfies
        // the disjunction), turning 0 matches into 1 and succeeding via
        // `try_reduce_from_lot` instead of erroring.
        let mut i = Inventory::new();
        i.add(lot(-10, 100, 1)); // short STK only; a sell is the same sign
        let res = i.try_reduce(
            &sell_stk(5),
            Some(&CostSpec::default()),
            BookingMethod::Strict,
        );
        assert!(
            matches!(res, Err(super::BookingError::NoMatchingLot { .. })),
            "strict reduction against a same-sign-only inventory must not match; got {res:?}"
        );
    }

    // ---- Insufficient-units accounting --------------------------------

    #[test]
    fn fifo_insufficient_reports_available() {
        // `available = requested - remaining`; kills the `-` → `+`/`/`
        // mutant in the insufficient branch.
        let inv = mk([lot(10, 100, 1)]);
        let err = inv
            .try_reduce(
                &sell_stk(15),
                Some(&CostSpec::default()),
                BookingMethod::Fifo,
            )
            .unwrap_err();
        match err {
            super::BookingError::InsufficientUnits {
                requested,
                available,
                ..
            } => {
                assert_eq!(requested, dec!(15));
                assert_eq!(available, dec!(10)); // 15 requested - 5 remaining
            }
            other => panic!("expected InsufficientUnits, got {other:?}"),
        }
    }

    // ---- STRICT single-lot path (try_reduce_from_lot) -----------------

    #[test]
    fn strict_single_lot_partial_cost_basis() {
        // Exactly one matching lot → try_reduce_from_lot; partial take.
        let inv = mk([lot(10, 100, 1)]);
        let r = try_reduce(&inv, &sell_stk(4), BookingMethod::Strict);
        assert_eq!(basis(&r), dec!(400)); // 4 * 100
    }

    #[test]
    fn strict_single_lot_over_reduction_errors() {
        // from_lot `requested > available` guard.
        let inv = mk([lot(10, 100, 1)]);
        let err = inv
            .try_reduce(
                &sell_stk(11),
                Some(&CostSpec::default()),
                BookingMethod::Strict,
            )
            .unwrap_err();
        assert!(matches!(err, super::BookingError::InsufficientUnits { .. }));
    }

    #[test]
    fn strict_single_lot_exact_full_reduction_succeeds() {
        // requested == available must succeed (kills from_lot `>` → `>=`).
        let inv = mk([lot(10, 100, 1)]);
        let r = try_reduce(&inv, &sell_stk(10), BookingMethod::Strict);
        assert_eq!(basis(&r), dec!(1000));
    }

    /// A STRICT (or `STRICT_WITH_SIZE`) reduction taking every matching lot
    /// lists them in the order they were added, as beancount lists its
    /// insertion-ordered inventory: a lot added second but dated earlier
    /// comes second. By date it came first, so the booked postings came out
    /// in the other order from beancount's.
    #[test]
    fn strict_total_match_lists_lots_in_the_order_they_were_added() {
        // Added first, dated the 20th; added second, dated the 5th.
        let inv = mk([lot(14, 207, 20), lot(4, 75, 5)]);
        for method in [BookingMethod::Strict, BookingMethod::StrictWithSize] {
            let r = try_reduce(&inv, &sell_stk(18), method);
            let order: Vec<Number> = r.matched.iter().map(|p| p.units.number.abs()).collect();
            assert_eq!(order, [dec!(14), dec!(4)], "{method:?}");
            assert_eq!(basis(&r), dec!(14) * dec!(207) + dec!(4) * dec!(75));
        }
    }

    // ---- HIFO matched units + insufficient accounting ----------------

    #[test]
    fn hifo_matched_units_and_insufficient_available() {
        let inv = mk([lot(10, 100, 1), lot(10, 300, 2)]);
        let r = try_reduce(&inv, &sell_stk(8), BookingMethod::Hifo);
        // 8 taken from the $300 lot (kills the split `take * signum -> +`).
        assert_eq!(r.matched[0].units.number.abs(), dec!(8));
        let err = inv
            .try_reduce(
                &sell_stk(25),
                Some(&CostSpec::default()),
                BookingMethod::Hifo,
            )
            .unwrap_err();
        match err {
            super::BookingError::InsufficientUnits { available, .. } => {
                assert_eq!(available, dec!(20)); // 20 held; kills `abs - remaining` mutants
            }
            other => panic!("expected InsufficientUnits, got {other:?}"),
        }
    }

    #[test]
    fn strict_from_lot_matched_units() {
        let inv = mk([lot(10, 100, 1)]);
        let r = try_reduce(&inv, &sell_stk(4), BookingMethod::Strict);
        assert_eq!(r.matched[0].units.number.abs(), dec!(4)); // kills from_lot split `* -> +`
    }

    // ---- StrictWithSize ----------------------------------------------

    #[test]
    fn strict_with_size_picks_exact_size_lot() {
        let inv = mk([lot(10, 100, 1), lot(5, 200, 2)]);
        let r = try_reduce(&inv, &sell_stk(5), BookingMethod::StrictWithSize);
        assert_eq!(basis(&r), dec!(1000)); // 5 @ $200, the exact-size lot
    }

    #[test]
    fn strict_with_size_takes_the_oldest_of_several_exact_size_lots() {
        // #2097. Two lots of the reduction's size, so size alone does not
        // disambiguate. Beancount sorts the size matches by `cost.date` and
        // takes the first; the choice decides both the basis realized and the
        // holding period of what survives.
        //
        // The lots are built in the OPPOSITE order to their dates, which is
        // what the old `find`-first-in-slot-order got wrong. Slot order is
        // insertion order and usually matches date order by accident — but a
        // lot carrying an explicit cost date is inserted when its transaction
        // books and dated whenever the user wrote. Verified against beancount
        // 3.2.3, which leaves the 100-cost lot standing.
        let inv = mk([lot(10, 100, 20), lot(10, 200, 5)]);
        let r = try_reduce(&inv, &sell_stk(10), BookingMethod::StrictWithSize);
        assert_eq!(
            basis(&r),
            dec!(2000),
            "must realize the OLDEST size match (day 5, cost 200), not the \
             first one stored (day 20, cost 100)"
        );
    }

    /// Two size matches sharing a date resolve by insertion order.
    ///
    /// The date comparison cannot separate these, so only the `i` in
    /// `min_by_key`'s key decides — and the comment above it promises a
    /// deterministic result. Nothing pinned that: reversing the slot tiebreak
    /// to `Reverse(i)` leaves all 485 core tests passing.
    ///
    /// Determinism here is not decoration. `report capgains` splits short from
    /// long on the surviving lot's acquisition date, and per-lot IRR keys
    /// eligibility off it, so a reduction that picks arbitrarily between two
    /// same-date lots moves tax figures between runs.
    #[test]
    fn strict_with_size_breaks_a_date_tie_by_insertion_order() {
        // Same date, same size, different costs — so the choice is visible in
        // the basis and nothing but the tiebreak can make it.
        let inv = mk([lot(10, 100, 7), lot(10, 200, 7)]);
        let r = try_reduce(&inv, &sell_stk(10), BookingMethod::StrictWithSize);
        assert_eq!(
            basis(&r),
            dec!(1000),
            "must take the FIRST of two same-date size matches (cost 100)",
        );
    }

    /// An undated size match loses to a dated one.
    ///
    /// `map_or((1, NaiveDate::MAX), ..)` sorts `None` last, on the reasoning
    /// that a booked lot always carries a date and an unbooked one is not what
    /// the user meant. That is a real decision — `None` sorts BEFORE `Some`
    /// naturally, so the encoding exists precisely to override it — and it was
    /// unpinned: flipping it to sort `None` first leaves the whole core suite
    /// green, along with `rustledger`, `rustledger-validate` and
    /// `rustledger-query`.
    #[test]
    fn strict_with_size_prefers_a_dated_lot_over_an_undated_lot() {
        let mut inv = Inventory::new();
        // Undated FIRST, so insertion order alone would pick it and cannot
        // be what produces the expected answer.
        inv.add(Position::with_cost(
            Amount::new(d(10), "STK"),
            Cost::new(d(100), "USD"),
        ));
        inv.add(lot(10, 200, 9));

        let r = try_reduce(&inv, &sell_stk(10), BookingMethod::StrictWithSize);
        assert_eq!(
            basis(&r),
            dec!(2000),
            "must take the DATED size match (cost 200), not the undated one",
        );
    }

    #[test]
    fn strict_with_size_ambiguous_without_exact_or_total() {
        let inv = mk([lot(10, 100, 1), lot(10, 200, 2)]);
        let err = inv
            .try_reduce(
                &sell_stk(5),
                Some(&CostSpec::default()),
                BookingMethod::StrictWithSize,
            )
            .unwrap_err();
        assert!(matches!(err, super::BookingError::AmbiguousMatch { .. }));
    }

    #[test]
    fn strict_with_size_total_match_falls_back_to_fifo() {
        let inv = mk([lot(10, 100, 1), lot(10, 200, 2)]);
        let r = try_reduce(&inv, &sell_stk(20), BookingMethod::StrictWithSize);
        assert_eq!(basis(&r), dec!(3000)); // total match → FIFO: 1000 + 2000

        // The basis alone cannot tell FIFO from LIFO here: a total match
        // consumes every matching lot, so any order sums to 3000. The name of
        // this test is about the ORDER, so assert it — flipping the fallback
        // to LIFO used to leave this green.
        assert_eq!(
            r.matched
                .iter()
                .map(|p| p.cost.as_ref().map(|c| c.number.clone()))
                .collect::<Vec<_>>(),
            vec![Some(dec!(100)), Some(dec!(200))],
            "oldest lot first",
        );
    }

    // ---- Mutating reduce() path (reduce_*) ----------------------------

    #[test]
    fn reduce_fifo_commits_and_basis() {
        let mut inv = mk([lot(10, 100, 1), lot(10, 200, 2)]);
        let r = inv
            .reduce(
                &sell_stk(15),
                Some(&CostSpec::default()),
                BookingMethod::Fifo,
            )
            .unwrap();
        assert_eq!(r.cost_basis.unwrap().number, dec!(2000));
        assert_eq!(inv.units("STK"), dec!(5)); // 20 - 15
    }

    #[test]
    fn reduce_on_large_shared_inventory_does_not_corrupt() {
        // Regression: the rich-workload profiler found a heap-corruption /
        // SIGSEGV when reducing an inventory that had been cloned (imbl O(1)
        // structural share, as the booking engine does for working copies).
        // In-place mutation of the SHARED imbl `Vector` double-freed the interned
        // `Arc<str>` inside `Position`. Needs >64 distinct lots so the `Vector`
        // spans multiple Arc-backed chunks — the representation that actually
        // shares (and corrupted). Without the fix this aborts/segfaults on drop.
        // 100 distinct-cost lots (>64 = the imbl chunk size) so the `Vector`
        // spans multiple Arc-backed chunks — the shared representation that
        // corrupted. Day stays a valid 1..=28 (lots remain distinct by cost).
        // The Miri CI job (`rustledger-core`, strict provenance) executes this
        // and flags the use-after-free deterministically when the guard is gone.
        let mut inv = mk((0i64..100).map(|i| lot(10, 100 + i, ((i % 28) + 1) as u32)));
        let snapshot = inv.clone(); // structurally shares chunks with `inv`
        inv.reduce(
            &sell_stk(700),
            Some(&CostSpec::default()),
            BookingMethod::Fifo,
        )
        .unwrap();
        assert_eq!(inv.units("STK"), dec!(300)); // 1000 - 700
        // The shared snapshot stays independent and intact; `units` re-reads
        // every interned currency, and dropping both must not double-free.
        assert_eq!(snapshot.units("STK"), dec!(1000));
    }

    #[test]
    fn reduce_hifo_commits_basis_units_insufficient() {
        let mut inv = mk([lot(10, 100, 1), lot(10, 300, 2)]);
        let r = inv
            .reduce(
                &sell_stk(15),
                Some(&CostSpec::default()),
                BookingMethod::Hifo,
            )
            .unwrap();
        assert_eq!(r.cost_basis.unwrap().number, dec!(3500)); // 10@300 + 5@100
        assert_eq!(r.matched[0].units.number.abs(), dec!(10)); // kills reduce_hifo split `* -> +`
        let mut inv2 = mk([lot(10, 100, 1)]);
        let err = inv2
            .reduce(
                &sell_stk(25),
                Some(&CostSpec::default()),
                BookingMethod::Hifo,
            )
            .unwrap_err();
        match err {
            super::BookingError::InsufficientUnits { available, .. } => {
                assert_eq!(available, dec!(10));
            }
            other => panic!("expected InsufficientUnits, got {other:?}"),
        }
    }

    #[test]
    fn reduce_average_only_matching_currency() {
        let mut i = Inventory::new();
        i.add(lot(10, 100, 2));
        i.add(Position::with_cost(
            Amount::new(dec!(10), "OTH"),
            Cost::new(dec!(888), "USD").with_date(naive_date(2024, 1, 1).unwrap()),
        ));
        let r = i
            .reduce(
                &sell_stk(5),
                Some(&CostSpec::default()),
                BookingMethod::Average,
            )
            .unwrap();
        assert_eq!(r.cost_basis.unwrap().number, dec!(500)); // only the STK lot
    }

    /// A date or label on an AVERAGE sale names no lot in the undated,
    /// unlabeled pool (#2627), in `reduce` and `try_reduce` alike, and the
    /// inventory is left untouched.
    #[test]
    fn reduce_average_refuses_a_date_or_label() {
        let mut i = Inventory::new();
        i.add(lot(10, 100, 2));
        let before = i.clone();
        for (spec, stated) in [
            (
                CostSpec::default().with_date(naive_date(2024, 1, 2).unwrap()),
                "2024-01-02",
            ),
            (CostSpec::default().with_label("lot-a"), "\"lot-a\""),
            (
                CostSpec::default()
                    .with_label("lot-a")
                    .with_date(naive_date(2024, 1, 9).unwrap()),
                "2024-01-09",
            ),
        ] {
            let expected = crate::BookingError::AverageSpecDateOrLabel {
                currency: "STK".into(),
                stated: stated.into(),
            };
            assert_eq!(
                i.try_reduce(&sell_stk(5), Some(&spec), BookingMethod::Average)
                    .unwrap_err(),
                expected
            );
            assert_eq!(
                i.reduce(&sell_stk(5), Some(&spec), BookingMethod::Average)
                    .unwrap_err(),
                expected
            );
            assert_eq!(i, before, "a refused sale leaves the pool alone");
            // Every other method reads a date or label as a filter.
            assert!(!matches!(
                i.try_reduce(&sell_stk(5), Some(&spec), BookingMethod::Fifo),
                Err(crate::BookingError::AverageSpecDateOrLabel { .. })
            ));
        }
        // Without one, the sale books from the pool.
        assert!(
            i.reduce(
                &sell_stk(5),
                Some(&CostSpec::default()),
                BookingMethod::Average
            )
            .is_ok()
        );
    }

    #[test]
    fn reduce_average_partial_multi_lot_matches_single_synthetic_lot() {
        // Regression: a partial AVERAGE sale across multiple lots matches a
        // SINGLE synthetic lot of the reduced quantity at the average cost, not
        // every underlying lot. Returning the full lot set made the consumer
        // (book.rs) expand the reduction into one posting per lot, emptying the
        // position and booking a garbage gain.
        let mut i = Inventory::new();
        i.add(lot(10, 150, 1));
        i.add(lot(10, 170, 2));
        let r = i
            .reduce(
                &sell_stk(5),
                Some(&CostSpec::default()),
                BookingMethod::Average,
            )
            .unwrap();

        // One synthetic matched lot at the average cost {160}; basis 5*160=800.
        // Long pool: the matched lot carries the inventory (positive) sign.
        assert_eq!(r.matched.len(), 1);
        assert_eq!(r.cost_basis.as_ref().unwrap().number, dec!(800));
        assert_eq!(r.matched[0].cost.as_ref().unwrap().number, dec!(160));
        assert_eq!(r.matched[0].units.number, dec!(5));

        // 15 STK remain as a single lot carrying the average cost {160}.
        assert_eq!(i.units("STK"), dec!(15));
        let remaining: Vec<&Position> = i
            .positions()
            .filter(|p| p.units.currency == "STK")
            .collect();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].cost.as_ref().unwrap().number, dec!(160));
    }

    #[test]
    fn merge_short_cover_preserves_the_matched_side() {
        let mut inventory = Inventory::new();
        inventory.add(lot(-3, 10, 1));
        inventory.add(lot(-2, 20, 2));
        let result = inventory
            .reduce_merge(&Amount::new(dec!(4), "STK"))
            .unwrap();
        assert_eq!(result.matched[0].units.number, dec!(-4));
        assert_eq!(result.cost_basis.unwrap().number, dec!(56));
        assert_eq!(inventory.units("STK"), dec!(-1));
    }

    #[test]
    fn reduce_average_short_cover_matched_lot_carries_inventory_sign() {
        // Covering a short (positive units reducing a negative pool) must return
        // a matched lot with the inventory (negative) sign, like FIFO/ordered.
        let mut i = Inventory::new();
        i.add(Position::with_cost(
            Amount::new(dec!(-10), "STK"),
            Cost::new(dec!(150), "USD"),
        ));
        let r = i
            .reduce(
                &Amount::new(dec!(5), "STK"),
                Some(&CostSpec::default()),
                BookingMethod::Average,
            )
            .unwrap();
        assert_eq!(r.matched.len(), 1);
        assert_eq!(r.matched[0].units.number, dec!(-5));
        // Short pool shrinks from -10 to -5.
        assert_eq!(i.units("STK"), dec!(-5));
    }

    /// AVERAGE pools only the side a reduction takes from (#2393).
    ///
    /// Holding a long of 5 at 102 and a short of 2 at 101, a sale of 2 comes
    /// from the long pool at 102 and leaves the short alone. Pooling every
    /// lot booked it at (510 - 202) / 3 = 102.67 and left `1 X {102.67}`, the
    /// short gone; a sale of 4 was refused as "available 3".
    #[test]
    fn reduce_average_pools_only_the_side_it_reduces() {
        let mixed = || {
            let mut i = Inventory::new();
            i.add(lot(5, 102, 1));
            i.add(lot(-2, 101, 1));
            i
        };
        let lots = |i: &Inventory| {
            let mut v: Vec<(Number, Number)> = i
                .positions()
                .map(|p| {
                    (
                        p.units.number.clone(),
                        p.cost.as_ref().expect("cost").number.clone(),
                    )
                })
                .collect();
            v.sort();
            v
        };

        // A sale takes from the long pool only.
        let mut sold = mixed();
        let r = sold
            .reduce(&Amount::new(d(-2), "STK"), None, BookingMethod::Average)
            .expect("the long pool has 5");
        assert_eq!(
            r.cost_basis.map(|a| a.number),
            Some(d(204)),
            "2 at the long pool's 102"
        );
        assert_eq!(
            lots(&sold),
            vec![(d(-2), d(101)), (d(3), d(102))],
            "the short is untouched"
        );

        // The whole long side is available, not the net of both sides.
        let mut sold_more = mixed();
        sold_more
            .reduce(&Amount::new(d(-4), "STK"), None, BookingMethod::Average)
            .expect("4 of a long 5, not 'available 3'");
        assert_eq!(lots(&sold_more), vec![(d(-2), d(101)), (d(1), d(102))]);

        // A cover takes from the short pool only.
        let mut covered = mixed();
        let r = covered
            .reduce(&Amount::new(d(1), "STK"), None, BookingMethod::Average)
            .expect("the short pool has 2");
        assert_eq!(r.cost_basis.map(|a| a.number), Some(d(101)));
        assert_eq!(
            lots(&covered),
            vec![(d(-1), d(101)), (d(5), d(102))],
            "the long is untouched"
        );

        // Tidying touches only this currency: an emptied STK position goes, a
        // zero position of another currency stays where it was.
        let mut tidy = Inventory::new();
        tidy.add(lot(5, 102, 1));
        tidy.add(Position::simple(Amount::new(d(3), "STK")));
        tidy.add(Position::simple(Amount::new(d(-3), "STK")));
        tidy.add(Position::simple(Amount::new(d(4), "USD")));
        tidy.add(Position::simple(Amount::new(d(-4), "USD")));
        tidy.reduce(&Amount::new(d(-1), "STK"), None, BookingMethod::Average)
            .expect("the long pool has 5");
        let zero = |c: &str| {
            tidy.positions()
                .any(|p| p.units.currency == c && p.is_empty())
        };
        assert!(
            !zero("STK"),
            "the emptied STK position is dropped with the pool"
        );
        assert!(zero("USD"), "another currency's positions are left alone");

        // More than the side holds is refused against that side's size.
        let err = mixed()
            .reduce(&Amount::new(d(3), "STK"), None, BookingMethod::Average)
            .expect_err("the short pool has only 2");
        assert!(
            matches!(err, super::BookingError::InsufficientUnits { ref available, .. } if *available == d(2)),
            "got {err:?}",
        );
    }

    #[test]
    fn merge_average_collapses_lots_to_single_weighted_lot() {
        // The realized balance of an AVERAGE account is one pool at the
        // weighted-average cost: (10*150 + 10*170) / 20 = 160.
        let mut i = Inventory::new();
        i.add(lot(10, 150, 1));
        i.add(lot(10, 170, 2));
        i.merge_average();
        let stk: Vec<&Position> = i
            .positions()
            .filter(|p| p.units.currency == "STK")
            .collect();
        assert_eq!(stk.len(), 1);
        assert_eq!(stk[0].units.number, dec!(20));
        assert_eq!(stk[0].cost.as_ref().unwrap().number, dec!(160));
    }

    /// A long and a short are two pools, merged apart (#2394).
    ///
    /// The input is realized, so the negative lots are shorts, not sales.
    /// Pooling both sides netted them into one lot nobody held: these four
    /// lots came out as `14 STK {184.43…}`, an average of the long and the
    /// short costs over the difference of their units.
    #[test]
    fn merge_average_pools_each_side_apart() {
        let short = |units: i64, cost: i64| {
            Position::with_cost(
                Amount::new(Number::from(units), "STK"),
                Cost::new(Number::from(cost), "USD"),
            )
        };
        let mut i = Inventory::new();
        i.add(lot(10, 150, 1));
        i.add(short(-2, 101));
        i.add(lot(10, 170, 2));
        i.add(short(-4, 104));
        i.merge_average();
        let mut stk: Vec<(Number, Number)> = i
            .positions()
            .filter(|p| p.units.currency == "STK")
            .map(|p| {
                (
                    p.units.number.clone(),
                    p.cost.as_ref().unwrap().number.clone(),
                )
            })
            .collect();
        stk.sort();
        assert_eq!(stk, vec![(dec!(-6), dec!(103)), (dec!(20), dec!(160))]);
    }

    /// The cost currency is part of the pool (#2543): two USD lots pool into
    /// one, two EUR lots into another, and the two never pool together. A
    /// side mixing cost currencies was left unmerged altogether, so the USD
    /// lots stayed two lots as well.
    #[test]
    fn merge_average_pools_each_cost_currency_apart() {
        let at = |units: i64, cost: i64, currency: &str, day: u32| {
            Position::with_cost(
                Amount::new(Number::from(units), "STK"),
                Cost::new(Number::from(cost), currency)
                    .with_date(naive_date(2024, 1, day).unwrap()),
            )
        };
        let mut i = Inventory::new();
        i.add(at(1, 100, "USD", 1));
        i.add(at(2, 90, "EUR", 2));
        i.add(at(2, 200, "USD", 3));
        i.add(at(2, 110, "EUR", 4));
        i.merge_average();
        let mut stk: Vec<(Number, Number, String, Option<crate::NaiveDate>)> = i
            .positions()
            .map(|p| {
                let c = p.cost.as_ref().unwrap();
                (
                    p.units.number.clone(),
                    c.number.clone(),
                    c.currency.to_string(),
                    c.date,
                )
            })
            .collect();
        stk.sort();
        assert_eq!(stk.len(), 2, "one pool per cost currency: {stk:?}");
        assert_eq!(
            (
                stk[0].0.clone(),
                stk[0].1.clone(),
                stk[0].2.as_str(),
                stk[0].3
            ),
            (dec!(3), dec!(500) / dec!(3), "USD", None)
        );
        assert_eq!(
            (
                stk[1].0.clone(),
                stk[1].1.clone(),
                stk[1].2.as_str(),
                stk[1].3
            ),
            (dec!(4), dec!(100), "EUR", None)
        );
    }

    #[test]
    fn merge_average_leaves_costless_positions_untouched() {
        let mut i = Inventory::new();
        i.add(Position::simple(Amount::new(dec!(100), "USD")));
        i.add(lot(10, 150, 1));
        i.merge_average();
        // Cash stays; the single STK lot stays a single lot.
        assert_eq!(i.units("USD"), dec!(100));
        assert_eq!(
            i.positions().filter(|p| p.units.currency == "STK").count(),
            1
        );
    }

    #[test]
    fn reduce_from_lot_matched_and_remaining_units() {
        let mut inv = mk([lot(10, 100, 1)]);
        let r = inv
            .reduce(
                &sell_stk(4),
                Some(&CostSpec::default()),
                BookingMethod::Strict,
            )
            .unwrap();
        assert_eq!(r.matched[0].units.number.abs(), dec!(4)); // kills reduce_from_lot split `* -> +`
        // Assert the stored POSITION units directly, not `units()` — the
        // latter reads a separate incremental cache, so it would not catch
        // a bug in `new_units = pos.units.number + units.number`.
        let remaining: Vec<_> = inv.position_list();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].units.number, dec!(6)); // 10 + (-4); kills `+ -> -`/`*`
        assert_eq!(inv.units("STK"), dec!(6)); // cache stays consistent
    }

    #[test]
    fn reduce_merge_filters_currency_sign_and_preserves_other_lots() {
        // Merge two long STK lots; a short STK lot (same sign as the
        // sell) and an unrelated OTH lot must be excluded from the merge
        // AND survive in the inventory.
        let mut inv = Inventory::new();
        inv.add(lot(10, 100, 1)); // long STK
        inv.add(lot(30, 200, 2)); // long STK
        inv.add(lot(-5, 999, 3)); // short STK — excluded by the sign filter
        inv.add(Position::with_cost(
            Amount::new(dec!(10), "OTH"), // different currency — excluded
            Cost::new(dec!(888), "USD").with_date(naive_date(2024, 1, 4).unwrap()),
        ));
        let spec = CostSpec {
            merge: true,
            ..CostSpec::default()
        };
        let r = inv
            .reduce(&sell_stk(20), Some(&spec), BookingMethod::Strict)
            .unwrap();
        // Only the two long STK lots merge: 40 units @ avg $175 → 20 * 175.
        // Including the short (sign) or OTH (currency) lot would change this.
        assert_eq!(r.cost_basis.unwrap().number, dec!(3500));
        // The excluded lots must still be present (kills the retain-index mutant).
        assert!(
            inv.position_list()
                .iter()
                .any(|p| p.units.currency.as_ref() == "OTH" && p.units.number == dec!(10)),
            "OTH lot must survive the merge"
        );
        assert!(
            inv.position_list()
                .iter()
                .any(|p| p.units.currency.as_ref() == "STK" && p.units.number == dec!(-5)),
            "short STK lot must survive the merge"
        );
    }

    #[test]
    fn reduce_none_exact_succeeds_over_reduction_shorts() {
        let mut inv = Inventory::new();
        inv.add(Position::simple(Amount::new(dec!(10), "STK")));
        assert!(
            inv.reduce(&sell_stk(10), None, BookingMethod::None).is_ok(),
            "exact NONE reduction should succeed"
        );
        // NONE performs no booking, so over-reduction shorts past zero
        // instead of erroring (#1686 — previously InsufficientUnits, which
        // made the outcome depend on whether zero was crossed in one step).
        let mut inv2 = Inventory::new();
        inv2.add(Position::simple(Amount::new(dec!(10), "STK")));
        assert!(
            inv2.reduce(&sell_stk(15), None, BookingMethod::None)
                .is_ok(),
            "NONE over-reduction must short, not error (#1686)"
        );
        assert_eq!(inv2.units("STK"), dec!(-5));
    }

    #[test]
    fn reduce_merge_uses_weighted_average() {
        let mut inv = mk([lot(10, 100, 1), lot(30, 200, 2)]);
        let spec = CostSpec {
            merge: true,
            ..CostSpec::default()
        };
        let r = inv
            .reduce(&sell_stk(20), Some(&spec), BookingMethod::Strict)
            .unwrap();
        assert_eq!(r.cost_basis.unwrap().number, dec!(3500)); // 20 @ avg $175
        assert_eq!(inv.units("STK"), dec!(20)); // 40 - 20
    }

    /// #2554 -- reductions whose arithmetic leaves `Decimal`'s mantissa.
    ///
    /// `Number::MAX` is a 29-digit integer, so `MAX` and a fractional lot
    /// cannot be summed or differenced exactly: `MAX - 0.48` rounds to `MAX`
    /// and `MAX + 0.6` rounds UP past the range. Each test below panicked or
    /// booked a wrong number before the fix.
    mod mantissa_edges {
        use super::*;
        use crate::BookingError;

        fn corp(units: Number, cost: Number, day: u32) -> Position {
            Position::with_cost(
                Amount::new(units, "CORP"),
                Cost::new(cost, "USD").with_date(naive_date(2020, 1, day).unwrap()),
            )
        }

        fn sell(units: Number) -> Amount {
            Amount::new(-units, "CORP")
        }

        fn holdings(inv: &Inventory) -> Vec<Number> {
            inv.positions().map(|p| p.units.number.clone()).collect()
        }

        fn small_lots_then_the_ceiling() -> Inventory {
            let mut inv = mk([corp(dec!(0.48), d(1), 1), corp(dec!(0.1), d(2), 2)]);
            inv.add(Position::simple(Amount::new(d(-1), "CORP")));
            inv.add(corp(Number::MAX, dec!(0.01), 3));
            inv
        }

        #[test]
        fn a_covering_lot_past_the_range_promotes() {
            let mut inv = small_lots_then_the_ceiling();
            let r = inv.reduce(
                &sell(Number::MAX),
                Some(&CostSpec::default()),
                BookingMethod::Fifo,
            );
            r.unwrap();
            assert_eq!(inv.units("CORP"), dec!(-0.42));
        }

        #[test]
        fn fifo_keeps_a_third_after_a_wide_sale_and_rejects_an_oversell() {
            let wide = Number::MAX * Number::MAX;
            let third = d(1) / d(3);
            let mut inv = mk([corp(third.clone(), d(5), 1), corp(wide.clone(), d(2), 2)]);
            let sell_fifo = |inv: &mut Inventory, n| {
                inv.reduce(&sell(n), Some(&CostSpec::default()), BookingMethod::Fifo)
            };
            let result = sell_fifo(&mut inv, wide.clone()).unwrap();
            assert_eq!(result.matched.len(), 2);
            assert_eq!(
                result.cost_basis.unwrap(),
                Amount::new(wide * d(2) + d(1), "USD")
            );
            assert_eq!(inv.units("CORP"), third);
            let before = holdings(&inv);
            let err = sell_fifo(&mut inv, d(1)).unwrap_err();
            assert!(
                matches!(err, BookingError::InsufficientUnits { available, .. } if available == third)
            );
            assert_eq!(holdings(&inv), before);
            assert_eq!(inv.units("CORP"), third);
        }

        #[test]
        fn a_fractional_remainder_never_drains_more_than_was_sold() {
            let big = Number::MAX - d(1);
            let mut inv = mk([corp(big.clone(), dec!(0.01), 2), corp(dec!(0.48), d(1), 1)]);
            let r = inv.reduce(&sell(big), Some(&CostSpec::default()), BookingMethod::Fifo);
            r.unwrap();
            assert_eq!(inv.units("CORP"), dec!(0.48));
        }

        #[test]
        fn a_remainder_that_returns_to_range_books_exactly() {
            let big = Number::MAX - d(1);
            let mut inv = mk([
                corp(big.clone(), dec!(0.01), 4),
                corp(dec!(0.48), d(1), 1),
                corp(dec!(0.48), d(2), 2),
                corp(dec!(0.04), d(3), 3),
            ]);
            let r = inv
                .reduce(
                    &sell(big.clone()),
                    Some(&CostSpec::default()),
                    BookingMethod::Fifo,
                )
                .expect("every take and every lot is a Number");
            let taken: Vec<Number> = r.matched.iter().map(|p| p.units.number.clone()).collect();
            assert_eq!(taken, [dec!(0.48), dec!(0.48), dec!(0.04), big - d(1)]);
            assert_eq!(holdings(&inv), [d(1)]);
        }

        #[test]
        fn a_lot_that_cannot_hold_its_remainder_promotes() {
            for method in [BookingMethod::Fifo, BookingMethod::Strict] {
                let mut inv = mk([corp(Number::MAX, dec!(0.01), 1)]);
                let r = inv.reduce(&sell(dec!(0.48)), Some(&CostSpec::default()), method);
                r.unwrap();
                assert_eq!(inv.units("CORP"), Number::MAX - dec!(0.48));
            }
        }

        #[test]
        fn a_sale_below_the_lot_resolution_promotes() {
            for method in [
                BookingMethod::Fifo,
                BookingMethod::Strict,
                BookingMethod::Average,
            ] {
                let mut inv = mk([corp(d(10), d(1), 1)]);
                let r = inv.reduce(
                    &sell(Number::new(1, 28)),
                    Some(&CostSpec::default()),
                    method,
                );
                r.unwrap();
                assert_eq!(inv.units("CORP"), d(10) - Number::new(1, 28));
            }
            // The same at magnitudes a token ledger reaches: 1e11 units, an
            // 18-decimal sale. beancount accepts it and rounds the lot.
            let mut inv = mk([corp(Number::new(100_000_000_000, 0), dec!(0.00001), 1)]);
            let r = inv.reduce(
                &sell(Number::new(1, 18)),
                Some(&CostSpec::default()),
                BookingMethod::Fifo,
            );
            r.unwrap();
            assert_eq!(
                inv.units("CORP"),
                Number::new(100_000_000_000, 0) - Number::new(1, 18)
            );
            // One digit fewer fits, and books exactly.
            let mut inv = mk([corp(d(1), d(1), 1)]);
            inv.reduce(
                &sell(Number::new(1, 28)),
                Some(&CostSpec::default()),
                BookingMethod::Fifo,
            )
            .expect("0.9999999999999999999999999999 is a Number");
            assert_eq!(holdings(&inv), [Number::ONE - Number::new(1, 28)]);
        }

        #[test]
        fn an_average_sale_past_the_range_promotes() {
            let k = Number::from_str_exact("39614081257132168796771975168").unwrap();
            let mut inv = mk([corp(Number::MAX, d(1), 1), corp(-Number::MAX, d(2), 2)]);
            inv.add(Position::simple(Amount::new(-k.clone(), "CORP")));
            let merge = CostSpec {
                merge: true,
                ..CostSpec::default()
            };
            // AVERAGE, and the `{*}` merge, which shares the hazard.
            for (spec, method) in [
                (None, BookingMethod::Average),
                (Some(&merge), BookingMethod::Strict),
            ] {
                let mut inv = inv.clone();
                let r = inv.reduce(&sell(k.clone()), spec, method);
                r.unwrap();
                assert_eq!(inv.units("CORP"), -k.clone() * 2);
            }
        }

        #[test]
        fn a_none_short_against_a_rounded_total_promotes() {
            let half = Number::from_str_exact("39614081257132168796771975168").unwrap();
            let mut inv = mk([
                corp(half, dec!(1.50), 1),
                corp(dec!(0.1), d(2), 2),
                corp(dec!(1.5), d(1), 3),
            ]);
            let before = holdings(&inv);
            let r = inv.reduce(&sell(Number::MAX - d(1)), None, BookingMethod::None);
            r.unwrap();
            assert_eq!(
                inv.units("CORP"),
                before.into_iter().sum::<Number>() - Number::MAX + d(1)
            );
        }

        #[test]
        fn a_pooled_sale_past_the_range_of_the_exact_total_promotes() {
            let build = || {
                let mut inv = mk([corp(d(1), d(1), 1), corp(dec!(-1.5), dec!(2.0), 2)]);
                inv.add(Position::simple(Amount::new(Number::MAX, "CORP")));
                inv.add(corp(dec!(0.1), d(3), 3));
                inv
            };
            let merge = CostSpec {
                merge: true,
                ..CostSpec::default()
            };
            for (spec, method) in [
                (None, BookingMethod::Average),
                (Some(&merge), BookingMethod::Strict),
            ] {
                let mut inv = build();
                let r = inv.reduce(&Amount::new(d(1), "CORP"), spec, method);
                r.unwrap();
                assert_eq!(inv.units("CORP"), Number::MAX + dec!(0.6));
            }
        }

        #[test]
        fn a_merge_sale_below_the_pool_resolution_promotes() {
            let merge = CostSpec {
                merge: true,
                ..CostSpec::default()
            };
            let mut inv = mk([corp(d(10), d(1), 1), corp(d(5), d(2), 2)]);
            let r = inv.reduce(
                &sell(Number::new(1, 28)),
                Some(&merge),
                BookingMethod::Strict,
            );
            r.unwrap();
            assert_eq!(inv.units("CORP"), d(15) - Number::new(1, 28));
        }

        #[test]
        fn a_none_short_keeps_the_cached_scale() {
            let mut inv = mk([corp(dec!(1.000), d(1), 1), corp(d(2), d(1), 2)]);
            inv.reduce(&sell(dec!(1.000)), None, BookingMethod::None)
                .expect("drains the first lot");
            let r = inv
                .reduce(&sell(d(5)), None, BookingMethod::None)
                .expect("NONE shorts");
            let matched: Vec<String> = r
                .matched
                .iter()
                .map(|p| p.units.number.to_string())
                .collect();
            assert_eq!(matched, ["2.000"]);
            let lots: Vec<String> = holdings(&inv).iter().map(ToString::to_string).collect();
            assert_eq!(lots, ["-3.000"]);
        }

        #[test]
        fn add_promotes_an_exact_total_past_the_range() {
            let mut inv = mk([corp(Number::MAX, d(1), 1)]);
            inv.add(corp(dec!(0.3), d(2), 2));
            assert_eq!(inv.units("CORP"), Number::MAX + dec!(0.3));
            // A fraction below the compact ceiling must also survive.
            let mut inv = mk([corp(Number::MAX - d(1), d(1), 1)]);
            inv.add(corp(dec!(0.3), d(2), 2));
            assert_eq!(inv.units("CORP"), Number::MAX - dec!(0.7));
        }

        #[test]
        fn a_none_drain_against_a_total_without_a_decimal_books() {
            let mut inv = mk([corp(d(10), d(1), 1), corp(Number::new(1, 28), d(1), 2)]);
            let r = inv
                .reduce(&sell(d(10)), None, BookingMethod::None)
                .expect("enough is held");
            let matched: Vec<Number> = r.matched.iter().map(|p| p.units.number.clone()).collect();
            assert_eq!(matched, [d(10)]);
            assert_eq!(holdings(&inv), [Number::new(1, 28)]);
        }

        #[test]
        fn add_checks_the_merged_lot_as_stored() {
            let simple = |n: Number| Position::simple(Amount::new(n, "CORP"));
            let mut inv = Inventory::new();
            inv.add(simple(
                Number::from_str_exact("10000000000000000000000000001").unwrap(),
            ));
            inv.add(corp(
                Number::from_str_exact("69228162514264337593543950333").unwrap(),
                Number::new(1, 28),
                1,
            ));
            inv.add(corp(dec!(0.5), d(1), 2));
            inv.add(simple(dec!(0.5)));
            assert_eq!(inv.units("CORP"), Number::MAX);
            inv.add(simple(dec!(0.1)));
            assert_eq!(inv.units("CORP"), Number::MAX + dec!(0.1));
        }

        #[test]
        fn a_none_buy_against_a_cache_drifted_across_zero_augments() {
            let mut inv = mk([corp(Number::new(10_000_000_000, 0), d(1), 1)]);
            for day in 2..12 {
                inv.add(corp(Number::new(1, 19), d(1), day));
            }
            // Opposite pairs at distinct costs, so nothing compacts the
            // cache back into agreement.
            for i in 0..30_i64 {
                let cost = Number::new(100 + i, 0);
                inv.add(corp(d(5), cost.clone(), 1));
                inv.add(corp(d(-5), cost + d(1000), 1));
            }
            let sale = Number::from_str_exact("10000000000.000000000000000001").unwrap();
            inv.reduce(&sell(sale), None, BookingMethod::None)
                .expect("drains");
            let r = inv.reduce(
                &Amount::new(Number::new(1, 18), "CORP"),
                None,
                BookingMethod::None,
            );
            assert!(r.is_ok(), "got {r:?}");
        }

        #[test]
        fn a_pooled_remainder_is_checked_as_stored() {
            let build = || {
                let mut inv = mk([corp(
                    Number::from_str_exact("79228162514264337593543950333").unwrap(),
                    d(1),
                    1,
                )]);
                inv.add(Position::simple(Amount::new(dec!(1.5), "CORP")));
                inv.add(corp(dec!(0.5), d(2), 2));
                inv
            };
            let merge = CostSpec {
                merge: true,
                ..CostSpec::default()
            };
            for (spec, method) in [
                (None, BookingMethod::Average),
                (Some(&merge), BookingMethod::Strict),
            ] {
                let mut inv = build();
                let r = inv.reduce(&sell(Number::new(1, 28)), spec, method);
                r.unwrap();
                assert_eq!(inv.units("CORP"), Number::MAX - Number::new(1, 28));
            }
        }

        #[test]
        fn a_multi_lot_sale_keeps_the_totals_scale() {
            for method in [
                BookingMethod::Fifo,
                BookingMethod::Lifo,
                BookingMethod::Hifo,
            ] {
                let mut inv = mk([corp(d(2), d(3), 1), corp(d(8), dec!(1.50), 2)]);
                inv.reduce(&sell(dec!(10.00)), Some(&CostSpec::default()), method)
                    .expect("sells both lots");
                inv.add(corp(d(1), d(2), 3));
                assert_eq!(inv.units("CORP"), d(1), "{method:?}");
            }
        }

        #[test]
        fn strict_total_match_is_decided_exactly() {
            let below = Number::MAX - d(1);
            // `0.48 + 0.1 + 1 + (MAX - 1)`; the cost-less `-2` keeps `add`'s
            // running total in range, as in `small_lots_then_the_ceiling`.
            let past_the_range = || {
                let mut inv = mk([
                    corp(dec!(0.48), d(1), 1),
                    corp(dec!(0.1), d(2), 2),
                    corp(d(1), d(3), 3),
                ]);
                inv.add(Position::simple(Amount::new(d(-2), "CORP")));
                inv.add(corp(Number::MAX - d(1), dec!(0.01), 4));
                inv
            };
            // `(MAX - 2) + 1.48`, which `Decimal` rounds to exactly `MAX - 1`,
            // the sale below.
            let rounds_to_the_sale = || {
                mk([
                    corp(below.clone() - d(1), dec!(0.01), 2),
                    corp(dec!(1.48), d(1), 1),
                ])
            };
            let fixtures: [(&str, &dyn Fn() -> Inventory, Number); 2] = [
                ("sum past the range", &past_the_range, Number::MAX),
                ("sum that rounds", &rounds_to_the_sale, below.clone()),
            ];
            for (what, build, sale) in fixtures {
                for method in [BookingMethod::Strict, BookingMethod::StrictWithSize] {
                    let mut inv = build();
                    let before = holdings(&inv);
                    let r = inv.reduce(&sell(sale.clone()), Some(&CostSpec::default()), method);
                    assert!(
                        matches!(r, Err(BookingError::AmbiguousMatch { .. })),
                        "{what} {method:?}: got {r:?}"
                    );
                    assert_eq!(holdings(&inv), before, "{what} {method:?}");
                }
            }
        }

        #[test]
        fn a_net_pushed_past_the_range_promotes() {
            let mut inv = mk([corp(Number::MAX, d(1), 1)]);
            inv.add(Position::simple(Amount::new(-Number::MAX, "CORP")));
            inv.add(corp(d(-1), d(2), 2));
            let spec = CostSpec::default().with_number(crate::CostNumber::PerUnit { value: d(1) });
            for method in [BookingMethod::Fifo, BookingMethod::Strict] {
                let mut inv = inv.clone();
                let r = inv.reduce(&sell(Number::MAX), Some(&spec), method);
                r.unwrap();
                assert_eq!(inv.units("CORP"), d(-1) - Number::MAX);
            }
        }

        #[test]
        fn a_none_short_that_cannot_be_held_promotes() {
            let mut inv = Inventory::new();
            inv.add(Position::simple(Amount::new(dec!(0.48), "CORP")));
            let r = inv.reduce(&sell(Number::MAX), None, BookingMethod::None);
            r.unwrap();
            assert_eq!(inv.units("CORP"), dec!(0.48) - Number::MAX);
        }
    }

    fn lot_at(units: Number, cost: Number, day: u32) -> Position {
        Position::with_cost(
            Amount::new(units, "STK"),
            Cost::new(cost, "USD").with_date(naive_date(2024, 1, day).unwrap()),
        )
    }

    #[test]
    fn stated_total_lot_costs_require_an_exact_product() {
        let total_spec = |total| {
            CostSpec::empty()
                .with_number(crate::CostNumber::Total { value: total })
                .with_currency("USD")
        };
        let sell = Amount::new(dec!(-1), "STK");
        let first = dec!(988.49).checked_div(dec!(3)).unwrap();
        let inv = mk([
            lot_at(dec!(3), first.clone(), 1),
            lot_at(dec!(4), dec!(329.495), 1),
            lot_at(dec!(1), dec!(340), 1),
        ]);
        // Both round to 329.50; the first is closer.
        let costs = inv.stated_total_lot_costs(&sell, &total_spec(dec!(329.50)), dec!(329.50));
        assert!(costs.is_empty());
        assert_eq!(
            inv.stated_total_lot_costs(&sell, &total_spec(first.clone()), first.clone())
                .as_slice(),
            &[first]
        );
        // None rounds to 329.60.
        assert!(
            inv.stated_total_lot_costs(&sell, &total_spec(dec!(329.60)), dec!(329.60))
                .is_empty()
        );
        // A tie keeps both, in slot order.
        let tie = mk([
            lot_at(dec!(250), dec!(99.996), 1),
            lot_at(dec!(250), dec!(100.004), 2),
        ]);
        let costs = tie.stated_total_lot_costs(&sell, &total_spec(dec!(100.00)), dec!(100.00));
        assert!(costs.is_empty());
        // The spec's date still filters.
        let dated = total_spec(dec!(100.00)).with_date(naive_date(2024, 1, 2).unwrap());
        let costs = tie.stated_total_lot_costs(&sell, &dated, dec!(100.00));
        assert!(costs.is_empty());
        // A purchase reduces nothing.
        let buy = Amount::new(dec!(1), "STK");
        assert!(
            tie.stated_total_lot_costs(&buy, &total_spec(dec!(100.00)), dec!(100.00))
                .is_empty()
        );
    }

    /// `reduce_among` previews as `try_reduce_among` and draws only from the
    /// listed costs; the method chooses among them.
    #[test]
    fn test_reduce_among_agrees_with_try_reduce_among() {
        let spec = CostSpec::empty().with_currency("USD");
        let lots = [
            lot_at(dec!(250), dec!(99.996), 1),
            lot_at(dec!(250), dec!(100.004), 2),
            lot_at(dec!(250), dec!(90), 3),
        ];
        let sell = Amount::new(dec!(-1), "STK");
        let among = [dec!(99.996), dec!(100.004)];
        for method in [
            BookingMethod::Strict,
            BookingMethod::StrictWithSize,
            BookingMethod::Fifo,
            BookingMethod::Lifo,
            BookingMethod::Hifo,
        ] {
            let mut live = mk(lots.clone());
            let preview = live.try_reduce_among(&sell, Some(&spec), method, &among);
            let done = live.reduce_among(&sell, Some(&spec), method, &among);
            assert_eq!(format!("{preview:?}"), format!("{done:?}"), "{method:?}");
            if let Ok(result) = done {
                let cost = result.matched[0].cost.as_ref().unwrap().number.clone();
                assert!(among.contains(&cost), "{method:?} took {cost}");
            }
        }
        // STRICT cannot choose between two costs; LIFO takes the newer of
        // the two, not the 90 lot added after them.
        let mut inv = mk(lots);
        assert!(matches!(
            inv.reduce_among(&sell, Some(&spec), BookingMethod::Strict, &among),
            Err(crate::BookingError::AmbiguousMatch { num_matches: 2, .. })
        ));
        let result = inv
            .reduce_among(&sell, Some(&spec), BookingMethod::Lifo, &among)
            .unwrap();
        assert_eq!(
            result.matched[0].cost.as_ref().unwrap().number,
            dec!(100.004)
        );
    }
}

#[cfg(test)]
mod average_numerator_tests {
    use super::*;
    #[test]
    fn exact_average_of_wide_and_fractional_costs() {
        let huge = Number::MAX * 100;
        let third = Number::ONE / 3;
        let a = Position::with_cost(
            Amount::new(Number::ONE, "ABC"),
            Cost::new(huge.clone(), "EUR"),
        );
        let b = Position::with_cost(
            Amount::new(Number::TWO, "ABC"),
            Cost::new(third.clone(), "EUR"),
        );
        let (price, currency) = weighted_average_cost(&[&a, &b], Number::from(3))
            .unwrap()
            .unwrap();
        assert_eq!(currency.as_str(), "EUR");
        assert_eq!(price * 3, huge + third * 2);
    }
}
