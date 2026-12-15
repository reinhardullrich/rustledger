//! Aggregation and grouping functions.

use rustc_hash::FxHashMap as HashMap;

use rustledger_core::Number;
use rustledger_core::{Amount, BookingMethod, Inventory, Position, Transaction};

use crate::ast::{Expr, Literal, Target, UnaryOperator};
use crate::error::QueryError;

use super::Executor;
use super::types::{PostingContext, Row, TableRow, Value};

impl<'a> Executor<'a> {
    /// Whether `query` aggregates: a target holds an aggregate, or it has a
    /// `GROUP BY` or `HAVING`. Its rows are then groups, not one per source
    /// row.
    pub(super) fn is_aggregate_query(query: &crate::ast::SelectQuery) -> bool {
        query
            .targets
            .iter()
            .any(|t| Self::is_aggregate_expr(&t.expr))
            || query.group_by.is_some()
            || query.having.is_some()
    }

    /// Refuse aggregates where bean-query's compiler refuses them, with its
    /// messages (beanquery 0.2.0, `compiler.py`): in WHERE and FROM, as a
    /// GROUP BY expression or a GROUP BY reference (ordinal or name) to an
    /// aggregate target, and an aggregate of an aggregate in a target. Each
    /// was accepted and answered something plausible and wrong: `WHERE
    /// count(*) > 1` an empty result, `GROUP BY count(*)` one row (#2827).
    ///
    /// # Errors
    ///
    /// [`QueryError::Aggregation`] naming the misplaced aggregate.
    pub(super) fn check_aggregate_placement(
        query: &crate::ast::SelectQuery,
    ) -> Result<(), QueryError> {
        let refuse = |message: String| Err(QueryError::Aggregation(message));
        if query
            .where_clause
            .as_ref()
            .is_some_and(Self::is_aggregate_expr)
        {
            return refuse("aggregates are not allowed in WHERE clause".to_string());
        }
        if query
            .from
            .as_ref()
            .and_then(|from| from.filter.as_ref())
            .is_some_and(Self::is_aggregate_expr)
        {
            return refuse("aggregates are not allowed in FROM clause".to_string());
        }
        for target in &query.targets {
            if Self::has_aggregate_of_aggregate(&target.expr) {
                return refuse("aggregates of aggregates are not allowed".to_string());
            }
        }
        let names: HashMap<String, &Expr> = query
            .targets
            .iter()
            .filter_map(|t| t.alias.as_ref().map(|a| (a.to_uppercase(), &t.expr)))
            .collect();
        for column in query.group_by.iter().flatten() {
            // A reference to a target, by 1-based position or by name. An
            // out-of-range position is reported where it is resolved.
            let referenced = match column {
                Expr::Literal(Literal::Number(n)) if n.is_integer() => n
                    .to_usize()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|i| query.targets.get(i))
                    .map(|t| &t.expr),
                Expr::Column(name) => names.get(&name.to_uppercase()).copied(),
                _ => None,
            };
            match referenced {
                Some(target) if Self::is_aggregate_expr(target) => {
                    return refuse(format!(
                        "GROUP-BY expressions may not reference aggregates: \"{column}\""
                    ));
                }
                Some(_) => {}
                None if Self::is_aggregate_expr(column) => {
                    return refuse(format!(
                        "GROUP-BY expressions may not be aggregates: \"{column}\""
                    ));
                }
                None => {}
            }
        }
        Ok(())
    }

    /// Whether an aggregate in `expr` (not under another aggregate) has an
    /// aggregate among its arguments, as `sum(cost(sum(position)))` does.
    /// bean-query collects a target's top-level aggregates the same way
    /// (`get_columns_and_aggregates`) and refuses a nested one.
    fn has_aggregate_of_aggregate(expr: &Expr) -> bool {
        match expr {
            Expr::Function(func) if Self::is_aggregate_function(&func.name) => {
                func.args.iter().any(Self::is_aggregate_expr)
            }
            Expr::Function(func) => func.args.iter().any(Self::has_aggregate_of_aggregate),
            Expr::BinaryOp(op) => {
                Self::has_aggregate_of_aggregate(&op.left)
                    || Self::has_aggregate_of_aggregate(&op.right)
            }
            Expr::UnaryOp(op) => Self::has_aggregate_of_aggregate(&op.operand),
            Expr::Paren(inner) => Self::has_aggregate_of_aggregate(inner),
            Expr::Attribute { operand, .. } | Expr::Subscript { operand, .. } => {
                Self::has_aggregate_of_aggregate(operand)
            }
            Expr::Between { value, low, high } => [value, low, high]
                .into_iter()
                .any(|e| Self::has_aggregate_of_aggregate(e)),
            Expr::Set(elements) => elements.iter().any(Self::has_aggregate_of_aggregate),
            _ => false,
        }
    }

    /// The aggregate functions, by name.
    pub(super) fn is_aggregate_function(name: &str) -> bool {
        matches!(
            name.to_uppercase().as_str(),
            "SUM" | "COUNT" | "MIN" | "MAX" | "FIRST" | "LAST" | "AVG"
        )
    }

    pub(super) fn is_aggregate_expr(expr: &Expr) -> bool {
        match expr {
            Expr::Function(func) => {
                // Check if this function itself is an aggregate
                if Self::is_aggregate_function(&func.name) {
                    return true;
                }
                // Also check if any argument contains an aggregate (e.g., units(sum(position)))
                func.args.iter().any(Self::is_aggregate_expr)
            }
            Expr::BinaryOp(op) => {
                Self::is_aggregate_expr(&op.left) || Self::is_aggregate_expr(&op.right)
            }
            Expr::UnaryOp(op) => Self::is_aggregate_expr(&op.operand),
            Expr::Paren(inner) => Self::is_aggregate_expr(inner),
            // A postfix access over an aggregate (first(entry).payee) is
            // itself aggregate — without this the query is misrouted down
            // the per-row path and silently returns NULL rows (#1800 review).
            Expr::Attribute { operand, .. } | Expr::Subscript { operand, .. } => {
                Self::is_aggregate_expr(operand)
            }
            // `number BETWEEN 0 AND count(*)`, `number IN (count(*), 2)`: the
            // aggregate is an operand like any other, so WHERE refuses it
            // with bean-query's reason rather than failing to compare, or
            // matching nothing (#2827).
            Expr::Between { value, low, high } => [value, low, high]
                .into_iter()
                .any(|e| Self::is_aggregate_expr(e)),
            Expr::Set(elements) => elements.iter().any(Self::is_aggregate_expr),
            _ => false,
        }
    }

    /// Extract non-aggregate expressions from SELECT targets for implicit GROUP BY.
    ///
    /// When aggregate functions are mixed with non-aggregated columns and no explicit
    /// GROUP BY is provided, Python beancount implicitly groups by the non-aggregated
    /// columns. This function extracts those columns.
    ///
    /// For example, in `SELECT sum(number), currency, account`:
    /// - `sum(number)` is an aggregate
    /// - `currency` and `account` are non-aggregates that should be grouped by
    ///
    /// Duplicate expressions are filtered out to avoid redundant evaluation during
    /// grouping and unnecessarily larger group keys.
    pub(super) fn extract_implicit_group_by_exprs(targets: &[Target]) -> Vec<Expr> {
        let mut non_aggregate_exprs = Vec::new();
        for target in targets {
            // Skip wildcard - it expands to all columns, not useful for grouping
            if matches!(target.expr, Expr::Wildcard) {
                continue;
            }
            // Only include non-aggregate expressions, and deduplicate
            if !Self::is_aggregate_expr(&target.expr) && !non_aggregate_exprs.contains(&target.expr)
            {
                non_aggregate_exprs.push(target.expr.clone());
            }
        }
        non_aggregate_exprs
    }
    /// Resolve GROUP BY expressions by substituting SELECT aliases.
    ///
    /// If a GROUP BY expression is a column name that matches a SELECT alias,
    /// replace it with the aliased expression. For example, in:
    ///   `SELECT month(date) AS m, COUNT(*) GROUP BY m`
    /// the GROUP BY `m` is resolved to `month(date)`.
    pub(super) fn resolve_group_by_aliases(
        group_exprs: &[Expr],
        targets: &[Target],
    ) -> Result<Vec<Expr>, QueryError> {
        let alias_map: HashMap<String, Expr> = targets
            .iter()
            .filter_map(|t| t.alias.as_ref().map(|a| (a.to_uppercase(), t.expr.clone())))
            .collect();

        group_exprs
            .iter()
            .map(|expr| {
                // Positional ordinal: `GROUP BY 1` groups by the 1st SELECT
                // column (1-based, beanquery/SQL semantics). Without this the
                // integer is grouped on as a constant, collapsing every row
                // into one group. Out-of-range positions error, matching the
                // `ORDER BY <n>` behavior, rather than silently collapsing.
                if let Expr::Literal(Literal::Number(n)) = expr
                    && n.is_integer()
                {
                    let idx = n.to_usize().and_then(|v| v.checked_sub(1));
                    let Some(target) = idx.and_then(|i| targets.get(i)) else {
                        return Err(QueryError::Evaluation(format!(
                            "GROUP BY position {n} is out of range (1..={})",
                            targets.len()
                        )));
                    };
                    return Ok(target.expr.clone());
                }
                if let Expr::Column(name) = expr
                    && let Some(target_expr) = alias_map.get(&name.to_uppercase())
                {
                    Ok(target_expr.clone())
                } else {
                    Ok(expr.clone())
                }
            })
            .collect()
    }

    pub(super) fn group_postings<'b>(
        &self,
        postings: &'b [PostingContext<'a>],
        group_by: Option<&Vec<Expr>>,
    ) -> Result<Vec<(Vec<Value>, Vec<&'b PostingContext<'a>>)>, QueryError> {
        if let Some(group_exprs) = group_by {
            // Use typed equality and preserve first-seen group order.
            let mut groups: Vec<(Vec<Value>, Vec<&PostingContext<'a>>)> = Vec::new();
            let mut index: HashMap<Vec<Value>, usize> = HashMap::default();

            for ctx in postings {
                let mut key_values = Vec::with_capacity(group_exprs.len());
                for expr in group_exprs {
                    key_values.push(self.evaluate_expr(expr, ctx)?);
                }
                if let Some(&i) = index.get(&key_values) {
                    groups[i].1.push(ctx);
                } else {
                    index.insert(key_values.clone(), groups.len());
                    groups.push((key_values, vec![ctx]));
                }
            }

            // Groups in insertion order for deterministic results
            Ok(groups)
        } else {
            // No GROUP BY — pure aggregate. Always return exactly one group
            // so that COUNT(*) returns 0 and SUM/AVG return NULL on empty input,
            // rather than producing an empty result set.
            Ok(vec![(Vec::new(), postings.iter().collect())])
        }
    }
    pub(super) fn evaluate_aggregate_row(
        &self,
        targets: &[Target],
        group: &[&PostingContext],
    ) -> Result<Row, QueryError> {
        let mut row = Vec::new();
        for target in targets {
            row.push(self.evaluate_aggregate_expr(&target.expr, group)?);
        }
        Ok(row)
    }

    fn method_for_account(&self, account: &str) -> BookingMethod {
        self.account_info
            .get(account)
            .and_then(|info| info.booking.as_deref())
            .and_then(|b| b.parse().ok())
            .unwrap_or(self.booking_method)
    }

    pub(super) fn account_is_average(&self, account: &str) -> bool {
        self.method_for_account(account) == BookingMethod::Average
    }

    /// Replay explicit merges with the account's normal method. Only AVERAGE
    /// should also pool the separate lots bought after the last merge.
    pub(super) fn pool_method(&self, account: &str) -> Option<BookingMethod> {
        let method = self.method_for_account(account);
        (method == BookingMethod::Average
            || self
                .account_info
                .get(account)
                .is_some_and(|info| info.merges_lots))
        .then_some(method)
    }

    /// `group`'s postings, all of one pooled account, realized the way
    /// `BALANCES` realizes an account and then presented as one pool per
    /// side ([`Inventory::merge_average`]).
    ///
    /// This used to sum the postings and pool every cost-bearing lot of a
    /// commodity. A sum holds each sale as a negative lot, and so does a
    /// short, so on an account holding both a long and a short the pool netted
    /// one into the other and printed a lot nobody held: `-2 X {101 USD}` and
    /// `3 X {102 USD}` came out as `1 X {104 USD}` (#2394). Nothing that looks
    /// only at the sum can tell the two apart; booking can. So the group is
    /// replayed through `BookingEngine::replay_transaction`, the canonical
    /// walk `BALANCES` and `account_balance` use, which takes each sale from
    /// its pool and leaves a short as a short.
    ///
    /// A group is a filtered subset of the account's postings, and replaying
    /// one is what `replay_transaction` is for (#1985): each transaction
    /// contributes only its postings in the group, in their order, and the
    /// pool is the one those postings alone would build.
    ///
    /// `None` when booking cannot realize the subset, such as a sale of more
    /// units than the group holds; the caller then keeps the plain sum.
    fn realize_group(group: &[(&Transaction, usize)], method: BookingMethod) -> Option<Inventory> {
        let mut subsets = Vec::new();
        let mut rest = group;
        while let Some(first) = rest.first() {
            let txn = first.0;
            // A transaction's postings are consecutive in the group: the scan
            // emits them together, in posting order.
            let run = rest
                .iter()
                .take_while(|ctx| std::ptr::eq(ctx.0, txn))
                .count();
            let mut subset = Transaction::new(txn.date, txn.narration.clone());
            subset.postings = rest[..run]
                .iter()
                .map(|&(_, index)| txn.postings[index].clone())
                .collect();
            subsets.push(subset);
            rest = &rest[run..];
        }
        realize_subsets(&subsets, method)
    }

    /// All sources use the same lot replay when the column still names a posting.
    fn sum_values<'s>(
        values: impl Iterator<Item = Result<(Value, Option<super::types::PostingRef<'s>>), QueryError>>,
    ) -> Result<Value, QueryError> {
        let mut total_inventory = Inventory::new();
        let mut total_number = Number::ZERO;
        let mut has_positions = false;
        let mut has_numbers = false;
        let mut has_booleans = false;

        // Pool each account independently, even in a consolidated group.
        let mut pools = std::collections::BTreeMap::new();
        for item in values {
            let (val, source) = item?;
            match val {
                Value::Amount(amt) => {
                    let pos = Position::simple(amt);
                    total_inventory.add(pos);
                    has_positions = true;
                }
                Value::Position(pos) => {
                    let total = source.as_ref().and_then(|origin| {
                        rustledger_booking::posting_lot_total(origin.posting, &pos.units)
                    });
                    let target =
                        if let Some((txn, index, method)) = source.and_then(|origin| origin.pool) {
                            let account = &txn.postings[index].account;
                            let (_, rows, plain) = pools
                                .entry(account)
                                .or_insert_with(|| (method, Vec::new(), Inventory::new()));
                            rows.push((txn, index));
                            plain
                        } else {
                            &mut total_inventory
                        };
                    target
                        .add_with_total(*pos, total)
                        .map_err(|e| QueryError::Evaluation(e.to_string()))?;
                    has_positions = true;
                }
                Value::Number(n) => {
                    total_number += n;
                    has_numbers = true;
                }
                // A boolean sum counts the true rows.
                Value::Boolean(b) => {
                    total_number += Number::from(u8::from(b));
                    has_booleans = true;
                }
                Value::Null => {}
                _ => {
                    return Err(QueryError::Type(
                        "SUM requires numeric or position value".to_string(),
                    ));
                }
            }
        }

        // Return appropriate type based on what was summed
        if has_positions {
            // If we have any amounts/positions, return as inventory
            // (also add any plain numbers as __NUMBER__ currency)
            if has_numbers && !total_number.is_zero() {
                total_inventory.add(Position::simple(Amount::new(
                    total_number,
                    "__NUMBER__".to_string(),
                )));
            }
            // A filter can omit the purchase. Keep the sum for that account alone.
            for (method, rows, plain) in pools.into_values() {
                total_inventory.merge(&Self::realize_group(&rows, method).unwrap_or(plain));
            }
            Ok(Value::Inventory(std::sync::Arc::new(total_inventory)))
        } else if has_numbers || has_booleans {
            // Pure number sum - return as Number
            Ok(Value::Number(total_number))
        } else {
            // No values summed (all nulls)
            Ok(Value::Null)
        }
    }

    pub(super) fn evaluate_aggregate_expr(
        &self,
        expr: &Expr,
        group: &[&PostingContext],
    ) -> Result<Value, QueryError> {
        match expr {
            Expr::Attribute { operand, name } => {
                Self::eval_attribute(self.evaluate_aggregate_expr(operand, group)?, name)
            }
            Expr::Subscript { operand, key } => {
                Self::eval_subscript(&self.evaluate_aggregate_expr(operand, group)?, key)
            }
            Expr::Function(func) => {
                match super::UpperName::new(&func.name).as_str() {
                    "COUNT" => {
                        if func.args.len() > 1 {
                            return Err(QueryError::InvalidArguments(
                                "COUNT".to_string(),
                                "expected 0 or 1 argument".to_string(),
                            ));
                        }
                        // SQL semantics (matching beanquery): COUNT(*) counts
                        // every row in the group, but COUNT(expr) counts only
                        // rows where expr is non-NULL — so e.g. COUNT(payee)
                        // skips payee-less transactions rather than counting all.
                        let count = match func.args.first() {
                            None | Some(Expr::Wildcard) => group.len(),
                            Some(arg) => {
                                let mut c = 0usize;
                                for ctx in group {
                                    if !matches!(self.evaluate_expr(arg, ctx)?, Value::Null) {
                                        c += 1;
                                    }
                                }
                                c
                            }
                        };
                        Ok(Value::Number(count.into()))
                    }
                    "SUM" => {
                        if func.args.len() != 1 {
                            return Err(QueryError::InvalidArguments(
                                "SUM".to_string(),
                                "expected 1 argument".to_string(),
                            ));
                        }
                        let from_postings = Self::is_position_column(func);
                        Self::sum_values(group.iter().map(|ctx| {
                            let value = self.evaluate_expr(&func.args[0], ctx)?;
                            let source = from_postings
                                .then(|| self.posting_ref(&ctx.transaction, ctx.posting_index));
                            Ok((value, source))
                        }))
                    }
                    "FIRST" => {
                        if func.args.len() != 1 {
                            return Err(QueryError::InvalidArguments(
                                "FIRST".to_string(),
                                "expected 1 argument".to_string(),
                            ));
                        }
                        // Find chronologically first posting (by transaction date).
                        //
                        // Deliberately stricter than Python: see beanquery#279.
                        // beanquery's `balance` column MUTATES a shared
                        // accumulator each time it is evaluated
                        // (`sources/beancount.py`), and its `FIRST.update`
                        // evaluates the operand only on a group's first row —
                        // so the postings after it never reach the accumulator
                        // and every later group reads a stale balance. The
                        // symptom is that the same `FIRST(balance)` returns
                        // different numbers depending on what ELSE is in the
                        // SELECT list, because adding `LAST(balance)` forces
                        // evaluation on every row and repairs the accumulator.
                        //
                        // rledger cannot have that bug by construction: the
                        // running balance is materialized onto each row during
                        // the scan (`execution.rs`, `track_balance`), so column
                        // reads are pure and no aggregate can change what
                        // another aggregate sees. Evaluating the operand once,
                        // here, is therefore safe.
                        //
                        // One genuine semantic difference remains, independent
                        // of that bug: "first" here means the chronologically
                        // earliest posting, where beanquery means the first row
                        // it happened to scan. So reordering entries that have
                        // DIFFERENT dates cannot change our answer, but it can
                        // change beanquery's.
                        //
                        // Ties are NOT broken by this: `min_by_key` keeps the
                        // earliest-scanned of several postings sharing the
                        // minimum date, so a same-date reorder moves our answer
                        // too. That is deterministic for a given input (rows
                        // arrive in `booking_sort_key` order) and matches what
                        // Python does with a tie, so it is left alone rather
                        // than invented here — BQL has no defined tie-break and
                        // picking one would be a divergence with no upstream
                        // behavior to compare against.
                        //
                        // Not masked in the BQL compat suite: its
                        // `first-balance-by-month` query selects
                        // `LAST(balance)` too, which makes beanquery evaluate
                        // `balance` on every row, and the two tools then agree
                        // (see that query in
                        // tests/compatibility/bql-queries.toml). The bug
                        // itself is re-verifiable via
                        // scripts/verify-first-balance-divergence.py.
                        //
                        // NULLs are skipped, as beanquery's `First.update`
                        // keeps its store empty until a non-NULL value
                        // arrives: `first(payee)` over a group whose earliest
                        // transaction has no payee is the first payee, not
                        // NULL (#2828). The stable sort keeps scan order among
                        // same-date postings, the tie rule above.
                        let mut ordered: Vec<_> = group.iter().collect();
                        ordered.sort_by_key(|c| c.transaction.date);
                        for ctx in ordered {
                            let value = self.evaluate_expr(&func.args[0], ctx)?;
                            if !matches!(value, Value::Null) {
                                return Ok(value);
                            }
                        }
                        Ok(Value::Null)
                    }
                    "LAST" => {
                        if func.args.len() != 1 {
                            return Err(QueryError::InvalidArguments(
                                "LAST".to_string(),
                                "expected 1 argument".to_string(),
                            ));
                        }
                        // Find chronologically last posting (by transaction date)
                        if let Some(ctx) = group.iter().max_by_key(|c| c.transaction.date) {
                            self.evaluate_expr(&func.args[0], ctx)
                        } else {
                            Ok(Value::Null)
                        }
                    }
                    "MIN" => {
                        if func.args.len() != 1 {
                            return Err(QueryError::InvalidArguments(
                                "MIN".to_string(),
                                "expected 1 argument".to_string(),
                            ));
                        }
                        let mut min_val: Option<Value> = None;
                        for ctx in group {
                            let val = self.evaluate_expr(&func.args[0], ctx)?;
                            if matches!(val, Value::Null) {
                                continue;
                            }
                            min_val = Some(match min_val {
                                None => val,
                                Some(current) => {
                                    if self.value_less_than(&val, &current)? {
                                        val
                                    } else {
                                        current
                                    }
                                }
                            });
                        }
                        Ok(min_val.unwrap_or(Value::Null))
                    }
                    "MAX" => {
                        if func.args.len() != 1 {
                            return Err(QueryError::InvalidArguments(
                                "MAX".to_string(),
                                "expected 1 argument".to_string(),
                            ));
                        }
                        let mut max_val: Option<Value> = None;
                        for ctx in group {
                            let val = self.evaluate_expr(&func.args[0], ctx)?;
                            if matches!(val, Value::Null) {
                                continue;
                            }
                            max_val = Some(match max_val {
                                None => val,
                                Some(current) => {
                                    if self.value_less_than(&current, &val)? {
                                        val
                                    } else {
                                        current
                                    }
                                }
                            });
                        }
                        Ok(max_val.unwrap_or(Value::Null))
                    }
                    "AVG" => {
                        if func.args.len() != 1 {
                            return Err(QueryError::InvalidArguments(
                                "AVG".to_string(),
                                "expected 1 argument".to_string(),
                            ));
                        }
                        let mut sum = Number::ZERO;
                        let mut count = 0i64;
                        for ctx in group {
                            let val = self.evaluate_expr(&func.args[0], ctx)?;
                            match val {
                                Value::Number(n) => {
                                    // Python scale semantics, same as SUM. The
                                    // accumulator and the division below are
                                    // one fix: #2046 landed this half alone,
                                    // found it changed nothing observable
                                    // because the division re-normalized, and
                                    // reverted it rather than ship a half-fix.
                                    sum += n;
                                    count += 1;
                                }
                                Value::Null => {}
                                _ => {
                                    return Err(QueryError::Type(
                                        "AVG expects numeric values".to_string(),
                                    ));
                                }
                            }
                        }
                        if count == 0 {
                            Ok(Value::Null)
                        } else {
                            Ok(Value::Number(sum / Number::from(count)))
                        }
                    }
                    _ => {
                        // Wildcard (*) is only valid as an argument to COUNT;
                        // reject it for any other function.
                        if func.args.iter().any(|a| matches!(a, Expr::Wildcard)) {
                            return Err(QueryError::InvalidArguments(
                                func.name.clone(),
                                "wildcard (*) is only allowed with COUNT".to_string(),
                            ));
                        }
                        // Non-aggregate function — check if any argument contains
                        // an aggregate (SUM, COUNT, etc.). If not, evaluate the whole
                        // expression with the first posting context, which preserves
                        // access to metadata, account info, etc.
                        let has_aggregate_arg = func.args.iter().any(Self::is_aggregate_expr);
                        if !has_aggregate_arg {
                            if let Some(ctx) = group.first() {
                                return self.evaluate_expr(expr, ctx);
                            }
                            return Ok(Value::Null);
                        }
                        // At least one arg contains an aggregate — evaluate all args
                        // in aggregate mode, then apply function to pre-evaluated values.
                        let mut evaluated_args = Vec::with_capacity(func.args.len());
                        for arg in &func.args {
                            evaluated_args.push(self.evaluate_aggregate_expr(arg, group)?);
                        }
                        self.evaluate_function_on_values(&func.name, &evaluated_args)
                    }
                }
            }
            Expr::Column(_) => {
                // For non-aggregate columns in aggregate query, take first value
                if let Some(ctx) = group.first() {
                    self.evaluate_expr(expr, ctx)
                } else {
                    Ok(Value::Null)
                }
            }
            Expr::BinaryOp(op) => {
                let left = self.evaluate_aggregate_expr(&op.left, group)?;
                if let Some(value) = self.short_circuit(op.op, &left)? {
                    return Ok(value);
                }
                let right = self.evaluate_aggregate_expr(&op.right, group)?;
                // Re-evaluate with computed values
                self.binary_op_on_values(op.op, &left, &right)
            }
            Expr::UnaryOp(op) => {
                let val = self.evaluate_aggregate_expr(&op.operand, group)?;
                self.unary_op_on_value(op.op, &val)
            }
            Expr::Paren(inner) => self.evaluate_aggregate_expr(inner, group),
            Expr::Between { value, low, high } => {
                let val = self.evaluate_aggregate_expr(value, group)?;
                let low_val = self.evaluate_aggregate_expr(low, group)?;
                let high_val = self.evaluate_aggregate_expr(high, group)?;
                let ge = self.compare_values(&val, &low_val, std::cmp::Ordering::is_ge)?;
                let le = self.compare_values(&val, &high_val, std::cmp::Ordering::is_le)?;
                match (ge, le) {
                    (Value::Boolean(g), Value::Boolean(l)) => Ok(Value::Boolean(g && l)),
                    _ => Err(QueryError::Type(
                        "BETWEEN requires comparable values".to_string(),
                    )),
                }
            }
            _ => {
                // For other expressions (Literal, Wildcard, Window), evaluate on first row.
                // When the group is empty (e.g. the WHERE clause matched zero rows), we
                // still evaluate bare literals so that queries of the form
                // `CONVERT(SUM(position), 'USD')` don't silently replace the 'USD'
                // argument with NULL and produce a misleading error downstream
                // (issue #902).
                //
                // We deliberately match only `Expr::Literal` here rather than calling
                // `evaluate_literal_expr` (which also handles `DATE(...)`, parenthesized,
                // and negated literals). That wider helper can surface real evaluation
                // errors (e.g. `DATE('bogus')`) that we would not want to swallow into
                // `NULL`. A bare literal is the only case where emptiness must not
                // mask the user's input, and it cannot fail to evaluate.
                if let Some(ctx) = group.first() {
                    self.evaluate_expr(expr, ctx)
                } else if let Expr::Literal(lit) = expr {
                    self.evaluate_literal(lit)
                } else {
                    Ok(Value::Null)
                }
            }
        }
    }
    pub(super) fn evaluate_having_filter(
        &self,
        having_expr: &Expr,
        row: &[Value],
        column_names: &[String],
        targets: &[Target],
        group: &[&PostingContext],
    ) -> Result<bool, QueryError> {
        // Build a map of column name -> index for quick lookup
        let col_map: HashMap<String, usize> = column_names
            .iter()
            .enumerate()
            .map(|(i, name)| (name.to_uppercase(), i))
            .collect();

        // Also map aliases
        let alias_map: HashMap<String, usize> = targets
            .iter()
            .enumerate()
            .filter_map(|(i, t)| t.alias.as_ref().map(|a| (a.to_uppercase(), i)))
            .collect();

        let val = self.evaluate_having_expr(having_expr, row, &col_map, &alias_map, group)?;

        match val {
            Value::Boolean(b) => Ok(b),
            Value::Null => Ok(false), // NULL is treated as false in HAVING
            _ => Err(QueryError::Type(
                "HAVING clause must evaluate to boolean".to_string(),
            )),
        }
    }
    pub(super) fn evaluate_having_expr(
        &self,
        expr: &Expr,
        row: &[Value],
        col_map: &HashMap<String, usize>,
        alias_map: &HashMap<String, usize>,
        group: &[&PostingContext],
    ) -> Result<Value, QueryError> {
        match expr {
            Expr::Attribute { operand, name } => Self::eval_attribute(
                self.evaluate_having_expr(operand, row, col_map, alias_map, group)?,
                name,
            ),
            Expr::Subscript { operand, key } => Self::eval_subscript(
                &self.evaluate_having_expr(operand, row, col_map, alias_map, group)?,
                key,
            ),
            Expr::Column(name) => {
                let upper_name = name.to_uppercase();
                // Try alias first, then column name
                if let Some(&idx) = alias_map.get(&upper_name) {
                    Ok(row.get(idx).cloned().unwrap_or(Value::Null))
                } else if let Some(&idx) = col_map.get(&upper_name) {
                    Ok(row.get(idx).cloned().unwrap_or(Value::Null))
                } else {
                    Err(QueryError::Evaluation(format!(
                        "Column '{name}' not found in SELECT clause for HAVING"
                    )))
                }
            }
            Expr::Literal(lit) => self.evaluate_literal(lit),
            Expr::Function(_) => {
                // Re-evaluate aggregate function on group
                self.evaluate_aggregate_expr(expr, group)
            }
            Expr::BinaryOp(op) => {
                let left = self.evaluate_having_expr(&op.left, row, col_map, alias_map, group)?;
                if let Some(value) = self.short_circuit(op.op, &left)? {
                    return Ok(value);
                }
                let right = self.evaluate_having_expr(&op.right, row, col_map, alias_map, group)?;
                self.binary_op_on_values(op.op, &left, &right)
            }
            Expr::UnaryOp(op) => {
                let val = self.evaluate_having_expr(&op.operand, row, col_map, alias_map, group)?;
                match op.op {
                    UnaryOperator::Not => {
                        let b = self.to_bool(&val)?;
                        Ok(Value::Boolean(!b))
                    }
                    UnaryOperator::Neg => match val {
                        Value::Number(n) => Ok(Value::Number(-n)),
                        _ => Err(QueryError::Type(
                            "Cannot negate non-numeric value".to_string(),
                        )),
                    },
                    UnaryOperator::IsNull => Ok(Value::Boolean(matches!(val, Value::Null))),
                    UnaryOperator::IsNotNull => Ok(Value::Boolean(!matches!(val, Value::Null))),
                }
            }
            Expr::Paren(inner) => self.evaluate_having_expr(inner, row, col_map, alias_map, group),
            Expr::Wildcard => Err(QueryError::Evaluation(
                "Wildcard not allowed in HAVING clause".to_string(),
            )),
            Expr::Window(_) => Err(QueryError::Evaluation(
                "Window functions not allowed in HAVING clause".to_string(),
            )),
            Expr::Between { value, low, high } => {
                let val = self.evaluate_having_expr(value, row, col_map, alias_map, group)?;
                let low_val = self.evaluate_having_expr(low, row, col_map, alias_map, group)?;
                let high_val = self.evaluate_having_expr(high, row, col_map, alias_map, group)?;

                let ge = self.compare_values(&val, &low_val, std::cmp::Ordering::is_ge)?;
                let le = self.compare_values(&val, &high_val, std::cmp::Ordering::is_le)?;

                match (ge, le) {
                    (Value::Boolean(g), Value::Boolean(l)) => Ok(Value::Boolean(g && l)),
                    _ => Err(QueryError::Type(
                        "BETWEEN requires comparable values".to_string(),
                    )),
                }
            }
            Expr::Set(elements) => {
                // Evaluate all elements and collect as Set (supports any value types)
                let mut values = Vec::with_capacity(elements.len());
                for elem in elements {
                    let val = self.evaluate_having_expr(elem, row, col_map, alias_map, group)?;
                    if !matches!(val, Value::Null) {
                        values.push(val);
                    }
                }
                Ok(Value::Set(values))
            }
        }
    }

    /// Evaluate an aggregate expression against a group of generic table rows.
    ///
    /// This mirrors [`Self::evaluate_aggregate_expr`] but operates on `&[TableRow]` (table rows)
    /// rather than `&[&PostingContext]`. Column values are resolved by name via `column_map`.
    pub(super) fn evaluate_aggregate_table_expr(
        &self,
        expr: &Expr,
        group: &[TableRow<'_>],
        column_map: &rustc_hash::FxHashMap<String, usize>,
    ) -> Result<Value, QueryError> {
        match expr {
            Expr::Attribute { operand, name } => Self::eval_attribute(
                self.evaluate_aggregate_table_expr(operand, group, column_map)?,
                name,
            ),
            Expr::Subscript { operand, key } => Self::eval_subscript(
                &self.evaluate_aggregate_table_expr(operand, group, column_map)?,
                key,
            ),
            Expr::Function(func) => {
                match super::UpperName::new(&func.name).as_str() {
                    "COUNT" => {
                        if func.args.len() > 1 {
                            return Err(QueryError::InvalidArguments(
                                "COUNT".to_string(),
                                "expected 0 or 1 argument".to_string(),
                            ));
                        }
                        // SQL semantics (matching beanquery): COUNT(*) counts
                        // every row; COUNT(col) counts only non-NULL values.
                        // Mirrors the posting-stream path in `evaluate_aggregate_row`.
                        let count = match func.args.first() {
                            None | Some(Expr::Wildcard) => group.len(),
                            Some(arg) => {
                                let mut c = 0usize;
                                for &row in group {
                                    let v = self.evaluate_subquery_expr(arg, row, column_map)?;
                                    if !matches!(v, Value::Null) {
                                        c += 1;
                                    }
                                }
                                c
                            }
                        };
                        Ok(Value::Number(count.into()))
                    }
                    "SUM" => {
                        if func.args.len() != 1 {
                            return Err(QueryError::InvalidArguments(
                                "SUM".to_string(),
                                "expected 1 argument".to_string(),
                            ));
                        }
                        // Replay the selected postings in booking order, even after
                        // ORDER BY or a saved table. FIRST and LAST keep the user's order.
                        let arg = Self::source_expr(&func.args[0]);
                        let sequence =
                            |r: &TableRow<'_>| r.origin.map_or(usize::MAX, |o| o.sequence);
                        let mut ordered;
                        let group = if let Expr::Column(c) = arg
                            && let Some(&index) = column_map.get(&c.to_lowercase())
                            && group
                                .iter()
                                .any(|r| r.origin.is_some_and(|o| o.holds_position(index)))
                            && !group.iter().is_sorted_by_key(sequence)
                        {
                            ordered = group.to_vec();
                            ordered.sort_by_key(sequence);
                            &ordered[..]
                        } else {
                            group
                        };
                        Self::sum_values(group.iter().map(|&row| {
                            let value =
                                self.evaluate_subquery_expr(&func.args[0], row, column_map)?;
                            let source = match arg {
                                Expr::Column(c) if matches!(value, Value::Position(_)) => {
                                    self.row_posting(row, column_map, c)
                                }
                                _ => None,
                            };
                            Ok((value, source))
                        }))
                    }
                    "FIRST" => {
                        if func.args.len() != 1 {
                            return Err(QueryError::InvalidArguments(
                                "FIRST".to_string(),
                                "expected 1 argument".to_string(),
                            ));
                        }
                        // The first non-NULL value, as beanquery's
                        // `First.update` keeps (#2828).
                        for &row in group {
                            let value =
                                self.evaluate_subquery_expr(&func.args[0], row, column_map)?;
                            if !matches!(value, Value::Null) {
                                return Ok(value);
                            }
                        }
                        Ok(Value::Null)
                    }
                    "LAST" => {
                        if func.args.len() != 1 {
                            return Err(QueryError::InvalidArguments(
                                "LAST".to_string(),
                                "expected 1 argument".to_string(),
                            ));
                        }
                        if let Some(&row) = group.last() {
                            self.evaluate_subquery_expr(&func.args[0], row, column_map)
                        } else {
                            Ok(Value::Null)
                        }
                    }
                    "MIN" => {
                        if func.args.len() != 1 {
                            return Err(QueryError::InvalidArguments(
                                "MIN".to_string(),
                                "expected 1 argument".to_string(),
                            ));
                        }
                        let mut min_val: Option<Value> = None;
                        for &row in group {
                            let val =
                                self.evaluate_subquery_expr(&func.args[0], row, column_map)?;
                            if matches!(val, Value::Null) {
                                continue;
                            }
                            min_val = Some(match min_val {
                                None => val,
                                Some(current) => {
                                    if self.value_less_than(&val, &current)? {
                                        val
                                    } else {
                                        current
                                    }
                                }
                            });
                        }
                        Ok(min_val.unwrap_or(Value::Null))
                    }
                    "MAX" => {
                        if func.args.len() != 1 {
                            return Err(QueryError::InvalidArguments(
                                "MAX".to_string(),
                                "expected 1 argument".to_string(),
                            ));
                        }
                        let mut max_val: Option<Value> = None;
                        for &row in group {
                            let val =
                                self.evaluate_subquery_expr(&func.args[0], row, column_map)?;
                            if matches!(val, Value::Null) {
                                continue;
                            }
                            max_val = Some(match max_val {
                                None => val,
                                Some(current) => {
                                    if self.value_less_than(&current, &val)? {
                                        val
                                    } else {
                                        current
                                    }
                                }
                            });
                        }
                        Ok(max_val.unwrap_or(Value::Null))
                    }
                    "AVG" => {
                        if func.args.len() != 1 {
                            return Err(QueryError::InvalidArguments(
                                "AVG".to_string(),
                                "expected 1 argument".to_string(),
                            ));
                        }
                        let mut sum = Number::ZERO;
                        let mut count = 0i64;
                        for &row in group {
                            let val =
                                self.evaluate_subquery_expr(&func.args[0], row, column_map)?;
                            match val {
                                Value::Number(n) => {
                                    // Python scale semantics, same as SUM. The
                                    // accumulator and the division below are
                                    // one fix: #2046 landed this half alone,
                                    // found it changed nothing observable
                                    // because the division re-normalized, and
                                    // reverted it rather than ship a half-fix.
                                    sum += n;
                                    count += 1;
                                }
                                Value::Null => {}
                                _ => {
                                    return Err(QueryError::Type(
                                        "AVG expects numeric values".to_string(),
                                    ));
                                }
                            }
                        }
                        if count == 0 {
                            Ok(Value::Null)
                        } else {
                            Ok(Value::Number(sum / Number::from(count)))
                        }
                    }
                    _ => {
                        // Wildcard (*) is only valid as an argument to COUNT;
                        // reject it for any other function.
                        if func.args.iter().any(|a| matches!(a, Expr::Wildcard)) {
                            return Err(QueryError::InvalidArguments(
                                func.name.clone(),
                                "wildcard (*) is only allowed with COUNT".to_string(),
                            ));
                        }
                        // Non-aggregate function: recursively evaluate args in aggregate mode
                        let mut evaluated_args = Vec::with_capacity(func.args.len());
                        for arg in &func.args {
                            evaluated_args
                                .push(self.evaluate_aggregate_table_expr(arg, group, column_map)?);
                        }
                        self.evaluate_function_on_values(&func.name, &evaluated_args)
                    }
                }
            }
            Expr::BinaryOp(op) => {
                let left = self.evaluate_aggregate_table_expr(&op.left, group, column_map)?;
                if let Some(value) = self.short_circuit(op.op, &left)? {
                    return Ok(value);
                }
                let right = self.evaluate_aggregate_table_expr(&op.right, group, column_map)?;
                self.binary_op_on_values(op.op, &left, &right)
            }
            Expr::UnaryOp(op) => {
                let val = self.evaluate_aggregate_table_expr(&op.operand, group, column_map)?;
                self.unary_op_on_value(op.op, &val)
            }
            Expr::Paren(inner) => self.evaluate_aggregate_table_expr(inner, group, column_map),
            Expr::Between { value, low, high } => {
                let val = self.evaluate_aggregate_table_expr(value, group, column_map)?;
                let low_val = self.evaluate_aggregate_table_expr(low, group, column_map)?;
                let high_val = self.evaluate_aggregate_table_expr(high, group, column_map)?;
                let ge = self.compare_values(&val, &low_val, std::cmp::Ordering::is_ge)?;
                let le = self.compare_values(&val, &high_val, std::cmp::Ordering::is_le)?;
                match (ge, le) {
                    (Value::Boolean(g), Value::Boolean(l)) => Ok(Value::Boolean(g && l)),
                    _ => Err(QueryError::Type(
                        "BETWEEN requires comparable values".to_string(),
                    )),
                }
            }
            _ => {
                // For non-aggregate expressions (Column, Literal, Wildcard, etc.),
                // evaluate on the first row of the group. This matches the behavior of
                // evaluate_aggregate_expr: GROUP BY correctness ensures all rows in a group
                // have the same value for the GROUP BY key columns.
                if let Some(&row) = group.first() {
                    self.evaluate_subquery_expr(expr, row, column_map)
                } else {
                    Ok(Value::Null)
                }
            }
        }
    }

    /// Evaluate a HAVING clause expression against a group of table rows.
    ///
    /// Mirrors [`Self::evaluate_having_expr`] but dispatches aggregate function calls to
    /// [`Self::evaluate_aggregate_table_expr`] instead of [`Self::evaluate_aggregate_expr`].
    pub(super) fn evaluate_having_table_expr(
        &self,
        expr: &Expr,
        row: &[Value],
        col_map: &HashMap<String, usize>,
        alias_map: &HashMap<String, usize>,
        group: &[TableRow<'_>],
        column_map: &rustc_hash::FxHashMap<String, usize>,
    ) -> Result<Value, QueryError> {
        match expr {
            Expr::Attribute { operand, name } => Self::eval_attribute(
                self.evaluate_having_table_expr(
                    operand, row, col_map, alias_map, group, column_map,
                )?,
                name,
            ),
            Expr::Subscript { operand, key } => Self::eval_subscript(
                &self.evaluate_having_table_expr(
                    operand, row, col_map, alias_map, group, column_map,
                )?,
                key,
            ),
            Expr::Column(name) => {
                let upper_name = name.to_uppercase();
                if let Some(&idx) = alias_map.get(&upper_name) {
                    Ok(row.get(idx).cloned().unwrap_or(Value::Null))
                } else if let Some(&idx) = col_map.get(&upper_name) {
                    Ok(row.get(idx).cloned().unwrap_or(Value::Null))
                } else {
                    Err(QueryError::Evaluation(format!(
                        "Column '{name}' not found in SELECT clause for HAVING"
                    )))
                }
            }
            Expr::Literal(lit) => self.evaluate_literal(lit),
            Expr::Function(_) => {
                // Re-evaluate aggregate function on the group of table rows
                self.evaluate_aggregate_table_expr(expr, group, column_map)
            }
            Expr::BinaryOp(op) => {
                let left = self.evaluate_having_table_expr(
                    &op.left, row, col_map, alias_map, group, column_map,
                )?;
                if let Some(value) = self.short_circuit(op.op, &left)? {
                    return Ok(value);
                }
                let right = self.evaluate_having_table_expr(
                    &op.right, row, col_map, alias_map, group, column_map,
                )?;
                self.binary_op_on_values(op.op, &left, &right)
            }
            Expr::UnaryOp(op) => {
                let val = self.evaluate_having_table_expr(
                    &op.operand,
                    row,
                    col_map,
                    alias_map,
                    group,
                    column_map,
                )?;
                match op.op {
                    UnaryOperator::Not => {
                        let b = self.to_bool(&val)?;
                        Ok(Value::Boolean(!b))
                    }
                    UnaryOperator::Neg => match val {
                        Value::Number(n) => Ok(Value::Number(-n)),
                        _ => Err(QueryError::Type(
                            "Cannot negate non-numeric value".to_string(),
                        )),
                    },
                    UnaryOperator::IsNull => Ok(Value::Boolean(matches!(val, Value::Null))),
                    UnaryOperator::IsNotNull => Ok(Value::Boolean(!matches!(val, Value::Null))),
                }
            }
            Expr::Paren(inner) => {
                self.evaluate_having_table_expr(inner, row, col_map, alias_map, group, column_map)
            }
            Expr::Wildcard => Err(QueryError::Evaluation(
                "Wildcard not allowed in HAVING clause".to_string(),
            )),
            Expr::Window(_) => Err(QueryError::Evaluation(
                "Window functions not allowed in HAVING clause".to_string(),
            )),
            Expr::Between { value, low, high } => {
                let val = self.evaluate_having_table_expr(
                    value, row, col_map, alias_map, group, column_map,
                )?;
                let low_val = self
                    .evaluate_having_table_expr(low, row, col_map, alias_map, group, column_map)?;
                let high_val = self
                    .evaluate_having_table_expr(high, row, col_map, alias_map, group, column_map)?;
                let ge = self.compare_values(&val, &low_val, std::cmp::Ordering::is_ge)?;
                let le = self.compare_values(&val, &high_val, std::cmp::Ordering::is_le)?;
                match (ge, le) {
                    (Value::Boolean(g), Value::Boolean(l)) => Ok(Value::Boolean(g && l)),
                    _ => Err(QueryError::Type(
                        "BETWEEN requires comparable values".to_string(),
                    )),
                }
            }
            Expr::Set(elements) => {
                let mut values = Vec::with_capacity(elements.len());
                for elem in elements {
                    let val = self.evaluate_having_table_expr(
                        elem, row, col_map, alias_map, group, column_map,
                    )?;
                    if !matches!(val, Value::Null) {
                        values.push(val);
                    }
                }
                Ok(Value::Set(values))
            }
        }
    }
}

/// One pooled account's selected postings, each transaction's as one
/// transaction of only those postings, in order, realized through booking and
/// presented as one pool per side: what `SUM(position)` shows for them
/// ([`Executor::realize_group`]), and what a filtered `BALANCES`
/// shows for a partly selected account (`scan_postings`, #2630).
///
/// `None` when booking cannot realize the subset, such as a sale of more
/// units than it holds; the caller then keeps the plain sum.
pub(super) fn realize_subsets(subsets: &[Transaction], method: BookingMethod) -> Option<Inventory> {
    let mut engine = rustledger_booking::BookingEngine::with_method(method);
    for subset in subsets {
        if engine.replay_transaction(subset).is_err() {
            return None;
        }
    }
    let mut realized = engine
        .into_inventories()
        .into_values()
        .next()
        .unwrap_or_default();
    rustledger_booking::present_inventory(method, &mut realized);
    Some(realized)
}
