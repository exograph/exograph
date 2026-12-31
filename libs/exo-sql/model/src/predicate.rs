// Copyright Exograph, Inc. All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file at the root of this repository.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

use exo_sql_core::{
    ColumnId, Database, RelationId,
    operation::{CaseSensitivity, DatabaseExtension, ParamEquality, PredicateExtensionPaths},
};

use crate::column_path::{ColumnPath, PhysicalColumnPath};

/// A predicate over `ColumnPath`s, so that resolvers don't have to deal with low-level concepts
/// such as joins and subselects. These are handled by the `transformer::*_transformer` modules,
/// which produce a predicate over concrete columns ([`exo_sql_core::operation::Predicate`]).
#[derive(Debug, PartialEq, Clone)]
pub enum AbstractPredicate<Ext: DatabaseExtension> {
    True,
    False,
    Eq(ColumnPath<Ext>, ColumnPath<Ext>),
    Neq(ColumnPath<Ext>, ColumnPath<Ext>),
    Lt(ColumnPath<Ext>, ColumnPath<Ext>),
    Lte(ColumnPath<Ext>, ColumnPath<Ext>),
    Gt(ColumnPath<Ext>, ColumnPath<Ext>),
    Gte(ColumnPath<Ext>, ColumnPath<Ext>),
    In(ColumnPath<Ext>, ColumnPath<Ext>),

    // string predicates
    StringLike(ColumnPath<Ext>, ColumnPath<Ext>, CaseSensitivity),
    StringStartsWith(ColumnPath<Ext>, ColumnPath<Ext>),
    StringEndsWith(ColumnPath<Ext>, ColumnPath<Ext>),

    // json predicates
    JsonContains(ColumnPath<Ext>, ColumnPath<Ext>),
    JsonContainedBy(ColumnPath<Ext>, ColumnPath<Ext>),
    JsonMatchKey(ColumnPath<Ext>, ColumnPath<Ext>),
    JsonMatchAnyKey(ColumnPath<Ext>, ColumnPath<Ext>),
    JsonMatchAllKeys(ColumnPath<Ext>, ColumnPath<Ext>),

    /// Database-specific predicate extension (e.g., pgvector distance predicates)
    Extension(Ext::PredicateExtension<ColumnPath<Ext>>),

    // Prefer AbstractPredicate::and(), which simplifies the clause
    And(Box<AbstractPredicate<Ext>>, Box<AbstractPredicate<Ext>>),
    // Prefer AbstractPredicate::or(), which simplifies the clause
    Or(Box<AbstractPredicate<Ext>>, Box<AbstractPredicate<Ext>>),
    // Prefer AbstractPredicate::not(), which simplifies the clause
    Not(Box<AbstractPredicate<Ext>>),

    /// True if some row related through `relation` satisfies `body` (`body` is true, not unknown),
    /// otherwise false. Unlike a comparison, it is never unknown.
    ///
    /// The body's [`ColumnPath::Physical`] paths start from the related row, and its
    /// [`ColumnPath::Outer`] paths from an enclosing row. A negation stays outside: `!Some(r, p)`
    /// (no related row satisfies `p`) and `Some(r, !p)` (some related row fails `p`) differ.
    Some {
        relation: RelationId,
        body: Box<AbstractPredicate<Ext>>,
    },
}

impl<Ext: DatabaseExtension> AbstractPredicate<Ext> {
    /// Compare two columns and reduce to a simpler predicate if possible.
    pub fn eq(lhs: ColumnPath<Ext>, rhs: ColumnPath<Ext>) -> AbstractPredicate<Ext> {
        if lhs == rhs {
            AbstractPredicate::True
        } else {
            // For literal columns, we can check for AbstractPredicate::False directly
            match lhs.param_eq(&rhs) {
                Some(false) => AbstractPredicate::False, // We don't need to check for `Some(true)`, since the above `lhs == rhs` check would have taken care of that
                _ => AbstractPredicate::Eq(lhs, rhs),
            }
        }
    }

    /// Compare two columns and reduce to a simpler predicate if possible
    pub fn neq(lhs: ColumnPath<Ext>, rhs: ColumnPath<Ext>) -> AbstractPredicate<Ext> {
        !Self::eq(lhs, rhs)
    }

    /// Logical and of two predicates, reducing to a simpler predicate if possible.
    pub fn and(lhs: AbstractPredicate<Ext>, rhs: AbstractPredicate<Ext>) -> AbstractPredicate<Ext> {
        match (lhs, rhs) {
            (AbstractPredicate::False, _) | (_, AbstractPredicate::False) => {
                AbstractPredicate::False
            }
            (AbstractPredicate::True, rhs) => rhs,
            (lhs, AbstractPredicate::True) => lhs,
            (lhs, rhs) if lhs == rhs => lhs,
            (lhs, rhs) => AbstractPredicate::And(Box::new(lhs), Box::new(rhs)),
        }
    }

    pub fn is_true(&self) -> bool {
        matches!(self, AbstractPredicate::True)
    }

    pub fn is_false(&self) -> bool {
        matches!(self, AbstractPredicate::False)
    }

    /// Logical or of two predicates, reducing to a simpler predicate if possible.
    pub fn or(lhs: AbstractPredicate<Ext>, rhs: AbstractPredicate<Ext>) -> AbstractPredicate<Ext> {
        match (lhs, rhs) {
            (AbstractPredicate::True, _) | (_, AbstractPredicate::True) => AbstractPredicate::True,
            (AbstractPredicate::False, rhs) => rhs,
            (lhs, AbstractPredicate::False) => lhs,
            (lhs, rhs) if lhs == rhs => lhs,
            (lhs, rhs) => AbstractPredicate::Or(Box::new(lhs), Box::new(rhs)),
        }
    }
}

impl<Ext: DatabaseExtension> From<bool> for AbstractPredicate<Ext> {
    fn from(b: bool) -> AbstractPredicate<Ext> {
        if b {
            AbstractPredicate::True
        } else {
            AbstractPredicate::False
        }
    }
}

impl<Ext: DatabaseExtension> std::ops::Not for AbstractPredicate<Ext> {
    type Output = AbstractPredicate<Ext>;

    fn not(self) -> Self::Output {
        match self {
            // Reduced to a simpler form when possible, else fall back to AbstractPredicate::Not
            AbstractPredicate::True => AbstractPredicate::False,
            AbstractPredicate::False => AbstractPredicate::True,
            AbstractPredicate::Eq(lhs, rhs) => AbstractPredicate::Neq(lhs, rhs),
            AbstractPredicate::Neq(lhs, rhs) => AbstractPredicate::Eq(lhs, rhs),
            AbstractPredicate::Lt(lhs, rhs) => AbstractPredicate::Gte(lhs, rhs),
            AbstractPredicate::Lte(lhs, rhs) => AbstractPredicate::Gt(lhs, rhs),
            AbstractPredicate::Gt(lhs, rhs) => AbstractPredicate::Lte(lhs, rhs),
            AbstractPredicate::Gte(lhs, rhs) => AbstractPredicate::Lt(lhs, rhs),
            predicate => AbstractPredicate::Not(Box::new(predicate)),
        }
    }
}

/// Extension methods for `AbstractPredicate`
pub trait AbstractPredicateExt<Ext: DatabaseExtension> {
    /// The paths from the predicate's row that a query over that row needs to join: the
    /// [`ColumnPath::Physical`] paths outside any [`AbstractPredicate::Some`], including those in
    /// a predicate used as a value. A `Some` reads its related rows itself, including any
    /// [`ColumnPath::Outer`] path in its body that refers to the predicate's row.
    fn column_paths(&self) -> Vec<&PhysicalColumnPath>;

    /// The columns of the predicate's row that it reads: the first column of each path from the
    /// row (including outer paths in a `Some`'s body that refer to the row), and the columns
    /// through which each `Some` outside any other `Some` finds its related rows.
    fn row_columns(&self, database: &Database) -> Vec<ColumnId>;
}

impl<Ext: DatabaseExtension> AbstractPredicateExt<Ext> for AbstractPredicate<Ext> {
    fn column_paths(&self) -> Vec<&PhysicalColumnPath> {
        let mut paths = vec![];
        collect_column_paths(self, 0, false, &mut paths);
        paths
    }

    fn row_columns(&self, database: &Database) -> Vec<ColumnId> {
        let mut paths = vec![];
        collect_column_paths(self, 0, true, &mut paths);
        let path_columns = paths
            .into_iter()
            .flat_map(|path| path.split_head().0.self_column_ids());

        let mut relations = vec![];
        collect_relations(self, &mut relations);
        let relation_columns = relations.into_iter().flat_map(|relation| {
            relation
                .column_pairs(database)
                .into_iter()
                .map(|pair| pair.self_column_id)
        });

        path_columns.chain(relation_columns).collect()
    }
}

/// Collect the paths from the row that a predicate `depth` levels of `Some` below the row reads,
/// including outer paths in a `Some`'s body if `include_outer`.
fn collect_column_paths<'a, Ext: DatabaseExtension>(
    predicate: &'a AbstractPredicate<Ext>,
    depth: usize,
    include_outer: bool,
    paths: &mut Vec<&'a PhysicalColumnPath>,
) {
    fn collect_operand<'a, Ext: DatabaseExtension>(
        operand: &'a ColumnPath<Ext>,
        depth: usize,
        include_outer: bool,
        paths: &mut Vec<&'a PhysicalColumnPath>,
    ) {
        match operand {
            ColumnPath::Physical(path) if depth == 0 => paths.push(path),
            ColumnPath::Outer {
                depth: outer_depth,
                path,
            } if *outer_depth == depth => paths.push(path),
            ColumnPath::Predicate(predicate) => {
                collect_column_paths(predicate, depth, include_outer, paths)
            }
            ColumnPath::Physical(_)
            | ColumnPath::Outer { .. }
            | ColumnPath::Param(_)
            | ColumnPath::Null => {}
        }
    }

    let mut operand = |operand| collect_operand(operand, depth, include_outer, paths);

    match predicate {
        AbstractPredicate::True | AbstractPredicate::False => {}
        AbstractPredicate::Eq(l, r)
        | AbstractPredicate::Neq(l, r)
        | AbstractPredicate::Lt(l, r)
        | AbstractPredicate::Lte(l, r)
        | AbstractPredicate::Gt(l, r)
        | AbstractPredicate::Gte(l, r)
        | AbstractPredicate::In(l, r)
        | AbstractPredicate::StringLike(l, r, _)
        | AbstractPredicate::StringStartsWith(l, r)
        | AbstractPredicate::StringEndsWith(l, r)
        | AbstractPredicate::JsonContains(l, r)
        | AbstractPredicate::JsonContainedBy(l, r)
        | AbstractPredicate::JsonMatchKey(l, r)
        | AbstractPredicate::JsonMatchAnyKey(l, r)
        | AbstractPredicate::JsonMatchAllKeys(l, r) => {
            operand(l);
            operand(r);
        }
        AbstractPredicate::Extension(ext) => ext.column_paths().into_iter().for_each(operand),
        AbstractPredicate::And(l, r) | AbstractPredicate::Or(l, r) => {
            collect_column_paths(l, depth, include_outer, paths);
            collect_column_paths(r, depth, include_outer, paths);
        }
        AbstractPredicate::Not(p) => collect_column_paths(p, depth, include_outer, paths),
        AbstractPredicate::Some { body, .. } => {
            if include_outer {
                collect_column_paths(body, depth + 1, include_outer, paths)
            }
        }
    }
}

/// Collect the relations of the `Some`s that aren't inside another `Some`.
fn collect_relations<Ext: DatabaseExtension>(
    predicate: &AbstractPredicate<Ext>,
    relations: &mut Vec<RelationId>,
) {
    fn collect_operand<Ext: DatabaseExtension>(
        operand: &ColumnPath<Ext>,
        relations: &mut Vec<RelationId>,
    ) {
        if let ColumnPath::Predicate(predicate) = operand {
            collect_relations(predicate, relations)
        }
    }

    match predicate {
        AbstractPredicate::True | AbstractPredicate::False => {}
        AbstractPredicate::Eq(l, r)
        | AbstractPredicate::Neq(l, r)
        | AbstractPredicate::Lt(l, r)
        | AbstractPredicate::Lte(l, r)
        | AbstractPredicate::Gt(l, r)
        | AbstractPredicate::Gte(l, r)
        | AbstractPredicate::In(l, r)
        | AbstractPredicate::StringLike(l, r, _)
        | AbstractPredicate::StringStartsWith(l, r)
        | AbstractPredicate::StringEndsWith(l, r)
        | AbstractPredicate::JsonContains(l, r)
        | AbstractPredicate::JsonContainedBy(l, r)
        | AbstractPredicate::JsonMatchKey(l, r)
        | AbstractPredicate::JsonMatchAnyKey(l, r)
        | AbstractPredicate::JsonMatchAllKeys(l, r) => {
            collect_operand(l, relations);
            collect_operand(r, relations);
        }
        AbstractPredicate::Extension(ext) => ext
            .column_paths()
            .into_iter()
            .for_each(|operand| collect_operand(operand, relations)),
        AbstractPredicate::And(l, r) | AbstractPredicate::Or(l, r) => {
            collect_relations(l, relations);
            collect_relations(r, relations);
        }
        AbstractPredicate::Not(p) => collect_relations(p, relations),
        AbstractPredicate::Some { relation, .. } => relations.push(*relation),
    }
}
