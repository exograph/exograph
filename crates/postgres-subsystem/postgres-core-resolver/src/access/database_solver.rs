// Copyright Exograph, Inc. All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file at the root of this repository.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

//! [`AccessSolver`] for the Postgres subsystem.
//!
//! This computes a predicate that can be either a boolean value or a residual expression that can
//! be passed down to the the underlying system (for example, a `where` clause to the database
//! query).
//!
//! This module differs from Deno/Wasm in that it has an additional primitive expression type,
//! `ColumnPath`, which we process into a predicate that we can pass to the database query.

use async_trait::async_trait;
use common::context::RequestContext;
use common::value::Val;

use core_model::access::AccessRelationalOp;
use core_resolver::access_solver::{
    AccessInput, AccessSolution, AccessSolver, AccessSolverError, eq_values, neq_values,
    reduce_common_primitive_expression,
};
use exo_sql_pg::{
    AbstractPredicate, ColumnPath, PgAbstractPredicate, PgColumnPath, PhysicalColumnPath,
    SQLParamContainer,
};
use postgres_core_model::{
    access::DatabaseAccessPrimitiveExpression, subsystem::PostgresCoreSubsystem,
};

use crate::cast;

use super::access_op::AbstractPredicateWrapper;

#[derive(Debug)]
enum SolvedPrimitiveExpression<'a> {
    Common(Option<Val>),
    /// A physical path and the number of scopes outward to its starting row.
    Column(&'a PhysicalColumnPath, usize),
}

/// Resolves each column in a database access rule relative to the row it belongs to.
///
/// Consider `self.replies.some(r => r.authorId == self.authorId)`. Both operands
/// refer to `comments.author_id`, but the rule compares the author of a reply
/// with the author of the original comment. With `scopes = &[Some("r")]`,
/// `r.authorId` starts at the current reply ([`ColumnPath::Physical`]) and
/// `self.authorId` starts one row out ([`ColumnPath::Outer`] at depth 1).
/// Keeping the rows distinct prevents the comparison from simplifying to `true`.
pub struct DatabaseAccessSolver<'a> {
    pub subsystem: &'a PostgresCoreSubsystem,
    /// Rows nested inside the implicit root `self`, outermost first.
    /// `Some(name)` binds a parameter. `None` represents an unnamed intermediate
    /// row in a relation path. Both count toward the depth of enclosing rows.
    pub scopes: &'a [Option<&'a str>],
}

impl DatabaseAccessSolver<'_> {
    /// Depth zero denotes the current row. Named parameters resolve to their
    /// innermost binding, while `self` (no parameter) always denotes the root.
    fn column_depth(&self, parameter: Option<&str>) -> Result<usize, AccessSolverError> {
        // Flattened paths start at the root even when they carry a parameter name.
        if self.scopes.is_empty() {
            return Ok(0);
        }

        match parameter {
            None => Ok(self.scopes.len()),
            Some(name) => self
                .scopes
                .iter()
                .rev()
                .position(|binding| *binding == Some(name))
                .ok_or_else(|| {
                    AccessSolverError::Generic(format!("Unbound access parameter '{name}'").into())
                }),
        }
    }
}

#[async_trait]
impl<'a> AccessSolver<'a, DatabaseAccessPrimitiveExpression, AbstractPredicateWrapper>
    for PostgresCoreSubsystem
{
    async fn solve_relational_op(
        &self,
        request_context: &RequestContext<'a>,
        input_value: Option<&AccessInput<'a>>,
        op: &AccessRelationalOp<DatabaseAccessPrimitiveExpression>,
    ) -> Result<AccessSolution<AbstractPredicateWrapper>, AccessSolverError> {
        DatabaseAccessSolver {
            subsystem: self,
            scopes: &[],
        }
        .solve_relational_op(request_context, input_value, op)
        .await
    }
}

#[async_trait]
impl<'a> AccessSolver<'a, DatabaseAccessPrimitiveExpression, AbstractPredicateWrapper>
    for DatabaseAccessSolver<'_>
{
    async fn solve_relational_op(
        &self,
        request_context: &RequestContext<'a>,
        _input_value: Option<&AccessInput<'a>>,
        op: &AccessRelationalOp<DatabaseAccessPrimitiveExpression>,
    ) -> Result<AccessSolution<AbstractPredicateWrapper>, AccessSolverError> {
        async fn reduce_primitive_expression<'a>(
            solver: &DatabaseAccessSolver<'_>,
            request_context: &'a RequestContext<'a>,
            expr: &'a DatabaseAccessPrimitiveExpression,
        ) -> Result<AccessSolution<SolvedPrimitiveExpression<'a>>, AccessSolverError> {
            Ok(match expr {
                DatabaseAccessPrimitiveExpression::Common(expr) => {
                    let primitive_expr =
                        reduce_common_primitive_expression(solver.subsystem, request_context, expr)
                            .await?;
                    AccessSolution::Solved(SolvedPrimitiveExpression::Common(primitive_expr))
                }
                DatabaseAccessPrimitiveExpression::Column(column_path, parameter) => {
                    let depth = solver.column_depth(parameter.as_deref())?;
                    AccessSolution::Solved(SolvedPrimitiveExpression::Column(column_path, depth))
                }
                DatabaseAccessPrimitiveExpression::Function(_, _) => {
                    // TODO: Fix this through better types
                    unreachable!("Function calls should not remain in the resolver expression")
                }
            })
        }

        let (left, right) = op.sides();
        let left = reduce_primitive_expression(self, request_context, left).await?;
        let right = reduce_primitive_expression(self, request_context, right).await?;

        let (left, right) = match (left, right) {
            (AccessSolution::Solved(left), AccessSolution::Solved(right)) => (left, right),
            _ => {
                return Ok(AccessSolution::skipped());
            } // If either side is None, we can't produce a predicate
        };

        type ColumnPredicateFn = fn(PgColumnPath, PgColumnPath) -> PgAbstractPredicate;
        type ValuePredicateFn = fn(Val, Val) -> PgAbstractPredicate;

        let helper = |column_predicate: ColumnPredicateFn,
                      value_predicate: ValuePredicateFn|
         -> Result<AccessSolution<PgAbstractPredicate>, AccessSolverError> {
            match (left, right) {
                (SolvedPrimitiveExpression::Common(None), _)
                // Unknown (see `AccessSolution`)
                | (_, SolvedPrimitiveExpression::Common(None)) => Ok(AccessSolution::Unsolvable {
                    true_when: AbstractPredicate::False,
                    false_when: AbstractPredicate::False,
                }),

                (
                    SolvedPrimitiveExpression::Column(left_col, left_depth),
                    SolvedPrimitiveExpression::Column(right_col, right_depth),
                ) => Ok(AccessSolution::Solved(column_predicate(
                    scoped_column_path(left_col, left_depth),
                    scoped_column_path(right_col, right_depth),
                ))),

                (
                    SolvedPrimitiveExpression::Common(Some(left_value)),
                    SolvedPrimitiveExpression::Common(Some(right_value)),
                ) => Ok(AccessSolution::Solved(value_predicate(
                    left_value,
                    right_value,
                ))),

                // The next two need to be handled separately, since we need to pass the left side
                // and right side to the predicate in the correct order. For example, `age > 18` is
                // different from `18 > age`.
                (
                    SolvedPrimitiveExpression::Common(Some(value)),
                    SolvedPrimitiveExpression::Column(column, depth),
                ) => {
                    let physical_column = column.leaf_column().get_column(&self.subsystem.database);

                    Ok(AccessSolution::Solved(column_predicate(
                        cast::literal_column_path(&value, &*physical_column.typ, op.needs_unnest())
                            .map_err(|e| {
                                AccessSolverError::Generic(
                                    format!("Failed to cast literal: '{value:?}': {e}").into(),
                                )
                            })?,
                        scoped_column_path(column, depth),
                    )))
                }

                (
                    SolvedPrimitiveExpression::Column(column, depth),
                    SolvedPrimitiveExpression::Common(Some(value)),
                ) => {
                    let physical_column = column.leaf_column().get_column(&self.subsystem.database);

                    let literal_column_path =
                        cast::literal_column_path(&value, &*physical_column.typ, op.needs_unnest())
                            .map_err(|e| {
                                AccessSolverError::Generic(
                                    format!("Failed to cast literal: '{value:?}': {e}").into(),
                                )
                            })?;

                    Ok(AccessSolution::Solved(column_predicate(
                        scoped_column_path(column, depth),
                        literal_column_path,
                    )))
                }
            }
        };

        let access_predicate = match op {
            AccessRelationalOp::Eq(..) => {
                helper(AbstractPredicate::eq, |left_value, right_value| {
                    eq_values(&left_value, &right_value).into()
                })
            }
            AccessRelationalOp::Neq(_, _) => {
                helper(AbstractPredicate::neq, |left_value, right_value| {
                    neq_values(&left_value, &right_value).into()
                })
            }
            // For the next four, we could optimize cases where values are comparable, but
            // for now, we generate a predicate and let the database handle it
            AccessRelationalOp::Lt(_, _) => {
                helper(AbstractPredicate::Lt, |left_value, right_value| {
                    AbstractPredicate::Lt(literal_column(left_value), literal_column(right_value))
                })
            }
            AccessRelationalOp::Lte(_, _) => {
                helper(AbstractPredicate::Lte, |left_value, right_value| {
                    AbstractPredicate::Lte(literal_column(left_value), literal_column(right_value))
                })
            }
            AccessRelationalOp::Gt(_, _) => {
                helper(AbstractPredicate::Gt, |left_value, right_value| {
                    AbstractPredicate::Gt(literal_column(left_value), literal_column(right_value))
                })
            }
            AccessRelationalOp::Gte(_, _) => {
                helper(AbstractPredicate::Gte, |left_value, right_value| {
                    AbstractPredicate::Gte(literal_column(left_value), literal_column(right_value))
                })
            }
            AccessRelationalOp::In(..) => helper(
                AbstractPredicate::In,
                |left_value, right_value| match right_value {
                    Val::List(values) => values.contains(&left_value).into(),
                    Val::Null => false.into(),
                    _ => unreachable!("The right side operand of `in` operator must be an array"), // This never happens see relational_op::in_relation_match
                },
            ),
        }?;

        Ok(access_predicate.map(AbstractPredicateWrapper))
    }
}

fn scoped_column_path(path: &PhysicalColumnPath, depth: usize) -> PgColumnPath {
    if depth == 0 {
        to_column_path(path)
    } else {
        ColumnPath::Outer {
            depth,
            path: path.clone(),
        }
    }
}

pub fn to_column_path(physical_column_path: &PhysicalColumnPath) -> PgColumnPath {
    ColumnPath::Physical(physical_column_path.clone())
}

/// Converts a value to a literal column path
pub fn literal_column(value: Val) -> PgColumnPath {
    match value {
        Val::Null => ColumnPath::Null,
        Val::Bool(v) => ColumnPath::Param(SQLParamContainer::bool(v)),
        Val::Number(v) => ColumnPath::Param(SQLParamContainer::i32(v.as_i64().unwrap() as i32)), // TODO: Deal with the exact number type
        Val::String(v) => ColumnPath::Param(SQLParamContainer::string(v)),
        Val::List(_) | Val::Object(_) | Val::Binary(_) | Val::Enum(_) => todo!(),
    }
}
