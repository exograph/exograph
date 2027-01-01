// Copyright Exograph, Inc. All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file at the root of this repository.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

//! What an [`AbstractPredicate`] means: whether it holds for a row, given the rows of each table.
//!
//! This is the reference for any translation of a predicate, such as to SQL: a translation must
//! select exactly the rows for which [`evaluate`] returns `Some(true)`.
//!
//! - A comparison is three-valued, as in SQL: it is unknown (`None`) if an operand is null,
//!   except that comparing with a literal null (`ColumnPath::Null`) asks whether the other
//!   operand is null (`IS NULL`, `IS NOT NULL`).
//! - A path through a relation is the value at its end, or null if a relation on the way has no
//!   row (a null key, or no row with the key).
//! - `And`, `Or` and `Not` follow three-valued (Kleene) logic.
//! - `Some` is two-valued: true if a related row satisfies its body (the body is true, not
//!   unknown), false otherwise.

use exo_sql_core::{
    ColumnId, Database, RelationId, TableId,
    column_path::ColumnPathLink,
    operation::{CaseSensitivity, DatabaseExtension},
};

use crate::{column_path::ColumnPath, predicate::AbstractPredicate};

/// An operator that compares two non-null values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    In,
    StringLike(CaseSensitivity),
    StringStartsWith,
    StringEndsWith,
    JsonContains,
    JsonContainedBy,
    JsonMatchKey,
    JsonMatchAnyKey,
    JsonMatchAllKeys,
}

/// The rows and values that a predicate is evaluated over.
pub trait EvaluationContext<Ext: DatabaseExtension> {
    /// A row of a table
    type Row: Clone;
    /// A non-null value of a column or a parameter
    type Value: Clone;

    /// All rows of the table
    fn rows(&self, table_id: TableId) -> Vec<Self::Row>;

    /// The value of the row's column (`None` if null)
    fn column_value(&self, row: &Self::Row, column_id: ColumnId) -> Option<Self::Value>;

    /// The value of a parameter (`None` if null)
    fn param_value(&self, param: &Ext::Param) -> Option<Self::Value>;

    /// The value of a boolean, for a predicate used as an operand
    fn bool_value(&self, value: bool) -> Self::Value;

    /// Apply the operator to two non-null values (`None` if the result is unknown)
    fn compare(&self, comparison: Comparison, lhs: &Self::Value, rhs: &Self::Value)
    -> Option<bool>;

    /// Evaluate a database-specific predicate, given a way to get the value of each operand
    fn extension(
        &self,
        extension: &Ext::PredicateExtension<ColumnPath<Ext>>,
        operand_value: &dyn Fn(&ColumnPath<Ext>) -> Option<Self::Value>,
    ) -> Option<bool>;
}

/// Whether `predicate` holds for `row` (`None` if unknown).
pub fn evaluate<Ext: DatabaseExtension, C: EvaluationContext<Ext>>(
    predicate: &AbstractPredicate<Ext>,
    row: &C::Row,
    context: &C,
    database: &Database,
) -> Option<bool> {
    Evaluator { context, database }.predicate(predicate, std::slice::from_ref(row))
}

struct Evaluator<'a, C> {
    context: &'a C,
    database: &'a Database,
}

impl<C> Evaluator<'_, C> {
    /// Whether `predicate` holds, where `rows` are the row the predicate is about (the last) and
    /// the rows that enclose it (one for each `Some` the predicate is in)
    fn predicate<Ext: DatabaseExtension>(
        &self,
        predicate: &AbstractPredicate<Ext>,
        rows: &[C::Row],
    ) -> Option<bool>
    where
        C: EvaluationContext<Ext>,
    {
        let compare = |comparison, lhs: &ColumnPath<Ext>, rhs: &ColumnPath<Ext>| {
            self.comparison(comparison, lhs, rhs, rows)
        };

        match predicate {
            AbstractPredicate::True => Some(true),
            AbstractPredicate::False => Some(false),

            AbstractPredicate::Eq(l, r) => compare(Comparison::Eq, l, r),
            AbstractPredicate::Neq(l, r) => compare(Comparison::Neq, l, r),
            AbstractPredicate::Lt(l, r) => compare(Comparison::Lt, l, r),
            AbstractPredicate::Lte(l, r) => compare(Comparison::Lte, l, r),
            AbstractPredicate::Gt(l, r) => compare(Comparison::Gt, l, r),
            AbstractPredicate::Gte(l, r) => compare(Comparison::Gte, l, r),
            AbstractPredicate::In(l, r) => compare(Comparison::In, l, r),

            AbstractPredicate::StringLike(l, r, case_sensitivity) => {
                compare(Comparison::StringLike(*case_sensitivity), l, r)
            }
            AbstractPredicate::StringStartsWith(l, r) => {
                compare(Comparison::StringStartsWith, l, r)
            }
            AbstractPredicate::StringEndsWith(l, r) => compare(Comparison::StringEndsWith, l, r),

            AbstractPredicate::JsonContains(l, r) => compare(Comparison::JsonContains, l, r),
            AbstractPredicate::JsonContainedBy(l, r) => compare(Comparison::JsonContainedBy, l, r),
            AbstractPredicate::JsonMatchKey(l, r) => compare(Comparison::JsonMatchKey, l, r),
            AbstractPredicate::JsonMatchAnyKey(l, r) => compare(Comparison::JsonMatchAnyKey, l, r),
            AbstractPredicate::JsonMatchAllKeys(l, r) => {
                compare(Comparison::JsonMatchAllKeys, l, r)
            }

            AbstractPredicate::Extension(extension) => self
                .context
                .extension(extension, &|operand| self.value(operand, rows)),

            AbstractPredicate::And(l, r) => {
                match (self.predicate(l, rows), self.predicate(r, rows)) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                }
            }
            AbstractPredicate::Or(l, r) => {
                match (self.predicate(l, rows), self.predicate(r, rows)) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                }
            }
            AbstractPredicate::Not(p) => self.predicate(p, rows).map(|value| !value),

            AbstractPredicate::Some { relation, body } => {
                let row = rows.last().expect("A predicate is about a row");
                let satisfied = self.related_rows(row, relation).into_iter().any(|related| {
                    let body_rows: Vec<C::Row> = rows
                        .iter()
                        .cloned()
                        .chain(std::iter::once(related))
                        .collect();
                    self.predicate(body, &body_rows) == Some(true)
                });
                Some(satisfied)
            }
        }
    }

    fn comparison<Ext: DatabaseExtension>(
        &self,
        comparison: Comparison,
        lhs: &ColumnPath<Ext>,
        rhs: &ColumnPath<Ext>,
        rows: &[C::Row],
    ) -> Option<bool>
    where
        C: EvaluationContext<Ext>,
    {
        // Comparing with a literal null asks whether the other side is null
        let null_test = match (lhs, rhs) {
            (ColumnPath::Null, ColumnPath::Null) => Some(true),
            (ColumnPath::Null, other) | (other, ColumnPath::Null) => {
                Some(self.value(other, rows).is_none())
            }
            _ => None,
        };

        if let Some(is_null) = null_test {
            return match comparison {
                Comparison::Eq => Some(is_null),
                Comparison::Neq => Some(!is_null),
                _ => None,
            };
        }

        let lhs = self.value(lhs, rows)?;
        let rhs = self.value(rhs, rows)?;
        self.context.compare(comparison, &lhs, &rhs)
    }

    /// The value of an operand (`None` if null)
    fn value<Ext: DatabaseExtension>(
        &self,
        operand: &ColumnPath<Ext>,
        rows: &[C::Row],
    ) -> Option<C::Value>
    where
        C: EvaluationContext<Ext>,
    {
        match operand {
            ColumnPath::Physical(path) => {
                let row = rows.last().expect("A predicate is about a row");
                self.path_value(row, path)
            }
            ColumnPath::Outer { depth, path } => {
                let row = rows
                    .len()
                    .checked_sub(depth + 1)
                    .and_then(|index| rows.get(index))
                    .expect("An outer path refers to a row that encloses it");
                self.path_value(row, path)
            }
            ColumnPath::Param(param) => self.context.param_value(param),
            ColumnPath::Null => None,
            ColumnPath::Predicate(predicate) => self
                .predicate(predicate, rows)
                .map(|value| self.context.bool_value(value)),
        }
    }

    /// The value at the end of a path from `row`, or `None` if it is null or a relation on the way
    /// has no row
    fn path_value<Ext: DatabaseExtension>(
        &self,
        row: &C::Row,
        path: &exo_sql_core::PhysicalColumnPath,
    ) -> Option<C::Value>
    where
        C: EvaluationContext<Ext>,
    {
        let (head, tail) = path.split_head();
        match head {
            ColumnPathLink::Leaf(column_id) => self.context.column_value(row, column_id),
            ColumnPathLink::Relation(link) => {
                assert!(
                    !link.is_one_to_many(self.database),
                    "A path goes through a one-to-many relation; use `Some` for it"
                );
                let tail = tail.expect("A relation link is followed by a column");
                let linked_rows = self.linked_rows(row, link.linked_table_id, &link.column_pairs);
                let linked_row = linked_rows.into_iter().next()?;
                self.path_value(&linked_row, &tail)
            }
        }
    }

    fn related_rows<Ext: DatabaseExtension>(
        &self,
        row: &C::Row,
        relation: &RelationId,
    ) -> Vec<C::Row>
    where
        C: EvaluationContext<Ext>,
    {
        self.linked_rows(
            row,
            relation.linked_table_id(self.database),
            &relation.column_pairs(self.database),
        )
    }

    /// The rows of the linked table whose foreign columns equal the row's self columns (a null
    /// never equals anything)
    fn linked_rows<Ext: DatabaseExtension>(
        &self,
        row: &C::Row,
        linked_table_id: TableId,
        column_pairs: &[exo_sql_core::relation::RelationColumnPair],
    ) -> Vec<C::Row>
    where
        C: EvaluationContext<Ext>,
    {
        let self_values: Option<Vec<C::Value>> = column_pairs
            .iter()
            .map(|pair| self.context.column_value(row, pair.self_column_id))
            .collect();

        let Some(self_values) = self_values else {
            return vec![];
        };

        self.context
            .rows(linked_table_id)
            .into_iter()
            .filter(|linked_row| {
                column_pairs
                    .iter()
                    .zip(&self_values)
                    .all(|(pair, self_value)| {
                        self.context
                            .column_value(linked_row, pair.foreign_column_id)
                            .and_then(|foreign_value| {
                                self.context
                                    .compare(Comparison::Eq, &foreign_value, self_value)
                            })
                            == Some(true)
                    })
            })
            .collect()
    }
}
