// Copyright Exograph, Inc. All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file at the root of this repository.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

use crate::NumericComparator;
use crate::core::pg_extension::PgPredicateExtension;
use crate::core::vector::VectorDistanceFunction;
use crate::{
    Column, PgAbstractPredicate, PgAbstractSelect, PgColumnPath, PgExtension,
    core::{ConcretePredicate, join::LeftJoin, select::Select, table::Table},
};
use exo_sql_core::{Database, RelationId, TableId};
use exo_sql_model::{
    AbstractPredicate, AliasedSelectionElement, ColumnPath, Selection, SelectionElement,
    column_path::{ColumnPathLink, RelationLink},
    selection_level::SelectionLevel,
    transformer::PredicateTransformer,
};

use super::Postgres;

impl PredicateTransformer<PgExtension> for Postgres {
    fn to_predicate(
        &self,
        predicate: &PgAbstractPredicate,
        selection_level: &SelectionLevel,
        tables_supplied: bool,
        database: &Database,
    ) -> ConcretePredicate {
        if tables_supplied {
            to_join_predicate(predicate, selection_level, database)
        } else {
            to_subselect_predicate(self, predicate, selection_level, database)
        }
    }
}

/// Predicate that assumes that the tables are already in the context (perhaps through a join).
///
/// The predicate generated will look like "concerts.price = $1 AND venues.name = $2". It assumes
/// that the join would have brought in "concerts" and "venues" through a join.
fn to_join_predicate(
    predicate: &PgAbstractPredicate,
    selection_level: &SelectionLevel,
    database: &Database,
) -> ConcretePredicate {
    to_concrete_predicate(
        predicate,
        &|column_path| leaf_column(column_path, selection_level, database),
        &|relation, body| {
            let row_table_id = relation.self_table_id(database);
            let row_scope = Scope {
                table_id: row_table_id,
                alias: selection_level.self_referencing_table_alias(row_table_id, database),
            };
            exists_predicate(relation, body, &[row_scope], database)
        },
    )
}

/// Convert an abstract predicate to a concrete one, with `leaf` converting each operand and
/// `some` converting each `Some`.
fn to_concrete_predicate(
    predicate: &PgAbstractPredicate,
    leaf: &dyn Fn(&PgColumnPath) -> Column,
    some: &dyn Fn(&RelationId, &PgAbstractPredicate) -> ConcretePredicate,
) -> ConcretePredicate {
    let recurse = |predicate| to_concrete_predicate(predicate, leaf, some);

    match predicate {
        AbstractPredicate::True => ConcretePredicate::True,
        AbstractPredicate::False => ConcretePredicate::False,

        AbstractPredicate::Eq(l, r) => ConcretePredicate::eq(leaf(l), leaf(r)),
        AbstractPredicate::Neq(l, r) => ConcretePredicate::neq(leaf(l), leaf(r)),
        AbstractPredicate::Lt(l, r) => ConcretePredicate::Lt(leaf(l), leaf(r)),
        AbstractPredicate::Lte(l, r) => ConcretePredicate::Lte(leaf(l), leaf(r)),
        AbstractPredicate::Gt(l, r) => ConcretePredicate::Gt(leaf(l), leaf(r)),
        AbstractPredicate::Gte(l, r) => ConcretePredicate::Gte(leaf(l), leaf(r)),
        AbstractPredicate::In(l, r) => ConcretePredicate::In(leaf(l), leaf(r)),

        AbstractPredicate::StringLike(l, r, cs) => {
            ConcretePredicate::StringLike(leaf(l), leaf(r), *cs)
        }
        AbstractPredicate::StringStartsWith(l, r) => {
            ConcretePredicate::StringStartsWith(leaf(l), leaf(r))
        }
        AbstractPredicate::StringEndsWith(l, r) => {
            ConcretePredicate::StringEndsWith(leaf(l), leaf(r))
        }

        AbstractPredicate::JsonContains(l, r) => ConcretePredicate::JsonContains(leaf(l), leaf(r)),
        AbstractPredicate::JsonContainedBy(l, r) => {
            ConcretePredicate::JsonContainedBy(leaf(l), leaf(r))
        }
        AbstractPredicate::JsonMatchKey(l, r) => ConcretePredicate::JsonMatchKey(leaf(l), leaf(r)),
        AbstractPredicate::JsonMatchAnyKey(l, r) => {
            ConcretePredicate::JsonMatchAnyKey(leaf(l), leaf(r))
        }
        AbstractPredicate::JsonMatchAllKeys(l, r) => {
            ConcretePredicate::JsonMatchAllKeys(leaf(l), leaf(r))
        }

        AbstractPredicate::Extension(PgPredicateExtension::VectorDistance {
            lhs,
            rhs,
            distance_function,
            comparator,
            threshold,
        }) => ConcretePredicate::Extension(PgPredicateExtension::VectorDistance {
            lhs: leaf(lhs),
            rhs: leaf(rhs),
            distance_function: *distance_function,
            comparator: *comparator,
            threshold: leaf(threshold),
        }),

        AbstractPredicate::And(l, r) => ConcretePredicate::and(recurse(l), recurse(r)),
        AbstractPredicate::Or(l, r) => ConcretePredicate::or(recurse(l), recurse(r)),
        AbstractPredicate::Not(p) => ConcretePredicate::Not(Box::new(recurse(p))),

        AbstractPredicate::Some { relation, body } => some(relation, body),
    }
}

/// A row that the body of a `Some` can refer to: the row of the table with the alias.
#[derive(Debug, Clone)]
struct Scope {
    table_id: TableId,
    alias: Option<String>,
}

/// `EXISTS` over the rows related through `relation` to the innermost row of `scopes` that
/// satisfy `body`. For example, for the venues with a concert named "C1":
///
/// ```sql
/// EXISTS (SELECT '1' FROM "concerts" AS "concerts$exists1"
///   WHERE "concerts$exists1"."venue_id" = "venues"."id" AND "concerts$exists1"."name" = $1)
/// ```
///
/// Each nesting of `Some` aliases its table, so that the body can tell its row from the
/// enclosing rows, even through a self-relation.
fn exists_predicate(
    relation: &RelationId,
    body: &PgAbstractPredicate,
    scopes: &[Scope],
    database: &Database,
) -> ConcretePredicate {
    let row_scope = scopes
        .last()
        .expect("A `Some` has a row whose relation it follows");

    let related_table_id = relation.linked_table_id(database);
    let related_scope = Scope {
        table_id: related_table_id,
        alias: Some(format!(
            "{}$exists{}",
            database
                .get_table(related_table_id)
                .name
                .fully_qualified_name_with_sep("$"),
            scopes.len()
        )),
    };

    let correlation =
        relation
            .column_pairs(database)
            .into_iter()
            .fold(ConcretePredicate::True, |acc, pair| {
                ConcretePredicate::and(
                    acc,
                    ConcretePredicate::Eq(
                        Column::physical(pair.foreign_column_id, related_scope.alias.clone()),
                        Column::physical(pair.self_column_id, row_scope.alias.clone()),
                    ),
                )
            });

    let body_scopes: Vec<Scope> = scopes
        .iter()
        .cloned()
        .chain(std::iter::once(related_scope.clone()))
        .collect();

    let body = to_concrete_predicate(
        body,
        &|column_path| scoped_leaf_column(column_path, &body_scopes, database),
        &|relation, body| exists_predicate(relation, body, &body_scopes, database),
    );

    ConcretePredicate::Exists(Box::new(Select {
        table: Table::physical(related_table_id, related_scope.alias),
        columns: vec![Column::Constant("1".to_string())],
        predicate: ConcretePredicate::and(correlation, body),
        order_by: None,
        offset: None,
        limit: None,
        group_by: None,
        top_level_selection: false,
    }))
}

/// An operand in the body of a `Some`, whose paths start from a row of `scopes` (the innermost
/// for a physical path).
///
/// A path through relations is the value at its end, or null if a relation on the way has no
/// row, so it becomes a sub-select of that value:
///
/// ```sql
/// (SELECT "venues$exists1$path1"."name" FROM "venues" AS "venues$exists1$path1"
///   WHERE "venues$exists1$path1"."id" = "concerts$exists1"."venue_id")
/// ```
fn scoped_leaf_column(column_path: &PgColumnPath, scopes: &[Scope], database: &Database) -> Column {
    let (scope, path) = match column_path {
        ColumnPath::Physical(path) => (scopes.last(), path),
        ColumnPath::Outer { depth, path } => (
            scopes
                .len()
                .checked_sub(depth + 1)
                .and_then(|index| scopes.get(index)),
            path,
        ),
        ColumnPath::Param(param) => return Column::Param(param.clone()),
        ColumnPath::Null => return Column::Null,
        ColumnPath::Predicate(_) => unreachable!(),
    };
    let scope = scope.expect("An outer path refers to a row that encloses it");

    let (head, tail) = path.split_head();
    let ColumnPathLink::Relation(first_link) = head else {
        return Column::physical(path.leaf_column(), scope.alias.clone());
    };
    let tail = tail.expect("A relation link is followed by a column");

    let alias_prefix = scope.alias.clone().unwrap_or_else(|| {
        database
            .get_table(scope.table_id)
            .name
            .fully_qualified_name_with_sep("$")
    });
    let link_alias = |index: usize| format!("{alias_prefix}$path{index}");

    let link_predicate = |link: &RelationLink, self_alias: Option<String>, linked_alias: String| {
        link.column_pairs
            .iter()
            .fold(ConcretePredicate::True, |acc, pair| {
                ConcretePredicate::and(
                    acc,
                    ConcretePredicate::Eq(
                        Column::physical(pair.foreign_column_id, Some(linked_alias.clone())),
                        Column::physical(pair.self_column_id, self_alias.clone()),
                    ),
                )
            })
    };

    let check_many_to_one = |link: &RelationLink| {
        assert!(
            !ColumnPathLink::Relation(link.clone()).is_one_to_many(database),
            "A path in the body of a `Some` goes through a one-to-many relation; use a nested `Some`"
        );
    };

    check_many_to_one(&first_link);

    // The first related row is found through the scope's row; the rest are joined to it
    let mut table = Table::physical(first_link.linked_table_id, Some(link_alias(1)));
    let predicate = link_predicate(&first_link, scope.alias.clone(), link_alias(1));

    let mut index = 1;
    let mut rest = tail;
    loop {
        let (link, next) = rest.split_head();
        match link {
            ColumnPathLink::Leaf(column_id) => {
                return Column::SubSelect(Box::new(Select {
                    table,
                    columns: vec![Column::physical(column_id, Some(link_alias(index)))],
                    predicate,
                    order_by: None,
                    offset: None,
                    limit: None,
                    group_by: None,
                    top_level_selection: false,
                }));
            }
            ColumnPathLink::Relation(link) => {
                check_many_to_one(&link);
                let join_predicate =
                    link_predicate(&link, Some(link_alias(index)), link_alias(index + 1));
                table = Table::Join(Box::new(LeftJoin::new(
                    table,
                    Table::physical(link.linked_table_id, Some(link_alias(index + 1))),
                    join_predicate,
                )));
                index += 1;
                rest = next.expect("A relation link is followed by a column");
            }
        }
    }
}

/// Predicate that doesn't assume that the tables are already in the context and it is this
/// predicate's job to bring in the tables being referred to.
///
/// A simplification is if the predicate is on the root table, which is always in the context, it
/// will lean on the join predicate.
///
/// So, if the abstract predicate is concerts.venue.name = "Theatre", the concrete predicate will
/// be:
///
/// ```sql
/// WHERE "concerts"."id" IN (SELECT "concerts"."id" FROM "concerts" JOIN "venues" ON "concerts"."venue_id" = "venues"."id" WHERE "venues"."name" = $1)
/// ```
/// However, if the abstract predicate is concerts.title = "Theatre", the concrete predicate will be
/// (because of the simplification):
///
/// ```sql
/// WHERE "concerts"."title" = $1
/// ```
///
/// Here, without the simplification, the concrete predicate would be:
/// ```sql
/// WHERE "concerts"."id" IN (SELECT "concerts"."id" FROM "concerts" WHERE "concerts"."title" = $1)
/// ```
/// which will be correct, but unnecessarily complex.
fn to_subselect_predicate(
    transformer: &Postgres,
    predicate: &PgAbstractPredicate,
    selection_level: &SelectionLevel,
    database: &Database,
) -> ConcretePredicate {
    match attempt_subselect_predicate(predicate) {
        Some((relation_link, subselect_predicate)) => {
            form_subselect(relation_link, subselect_predicate, database, transformer)
        }
        None => match predicate {
            AbstractPredicate::And(p1, p2) => ConcretePredicate::and(
                to_subselect_predicate(transformer, p1, selection_level, database),
                to_subselect_predicate(transformer, p2, selection_level, database),
            ),

            AbstractPredicate::Or(p1, p2) => ConcretePredicate::or(
                to_subselect_predicate(transformer, p1, selection_level, database),
                to_subselect_predicate(transformer, p2, selection_level, database),
            ),
            _ => to_join_predicate(predicate, selection_level, database),
        },
    }
}

fn form_subselect(
    relation_link: RelationLink,
    predicate: PgAbstractPredicate,
    database: &Database,
    select_transformer: &Postgres,
) -> ConcretePredicate {
    let selection = Selection::Seq(
        relation_link
            .column_pairs
            .iter()
            .map(|column_pair| {
                let foreign_column_id = column_pair.foreign_column_id;
                let foreign_column = foreign_column_id.get_column(database);
                AliasedSelectionElement::new(
                    foreign_column.name.clone(),
                    SelectionElement::Physical(foreign_column_id),
                )
            })
            .collect(),
    );

    let abstract_select = PgAbstractSelect {
        table_id: relation_link.self_table_id,
        selection,
        predicate,
        order_by: None,
        offset: None,
        limit: None,
    };

    let select = select_transformer.compute_select(
        abstract_select,
        &SelectionLevel::TopLevel,
        true, // allow duplicate rows to be returned since this is going to be used as a part of `IN`
        database,
    );

    let select_column = Column::SubSelect(Box::new(select));

    ConcretePredicate::In(
        Column::ColumnArray(
            relation_link
                .column_pairs
                .iter()
                .map(|column_pair| Column::physical(column_pair.self_column_id, None))
                .collect(),
        ),
        select_column,
    )
}

fn leaf_column(
    column_path: &PgColumnPath,
    selection_level: &SelectionLevel,
    database: &Database,
) -> Column {
    match column_path {
        ColumnPath::Physical(links) => {
            let alias = match (selection_level.prefix(database), links.alias()) {
                (Some(prefix), Some(alias)) => Some(format!("{}${}", prefix, alias)),
                (None, Some(alias)) => Some(alias),
                _ => None,
            };
            Column::physical(links.leaf_column(), alias)
        }
        ColumnPath::Param(l) => Column::Param(l.clone()),
        ColumnPath::Null => Column::Null,
        ColumnPath::Outer { .. } => {
            unreachable!("An outer path appears only in the body of a `Some`")
        }
        ColumnPath::Predicate(_) => unreachable!(),
    }
}

fn attempt_subselect_predicate(
    predicate: &PgAbstractPredicate,
) -> Option<(RelationLink, PgAbstractPredicate)> {
    fn split(cp: &PgColumnPath) -> Option<(RelationLink, PgColumnPath)> {
        match cp {
            ColumnPath::Physical(physical_path) => {
                let (head, tail) = physical_path.split_head();
                match (head, tail) {
                    // If the tail is non-empty, the head will be a relation link (but the way we have expressed ColumnPath, we can't express that in the type system)
                    // TODO: Fix the type to express this
                    (ColumnPathLink::Relation(link), Some(tail)) => {
                        Some((link.clone(), ColumnPath::Physical(tail.clone())))
                    }
                    _ => None,
                }
            }
            ColumnPath::Param(_)
            | ColumnPath::Null
            | ColumnPath::Predicate(_)
            | ColumnPath::Outer { .. } => None,
        }
    }

    fn binary_operator(
        l: &PgColumnPath,
        r: &PgColumnPath,
        constructor: impl Fn(PgColumnPath, PgColumnPath) -> PgAbstractPredicate,
    ) -> Option<(RelationLink, PgAbstractPredicate)> {
        match split(l) {
            Some((l_link, l_tail)) => match split(r) {
                Some((r_link, r_tail)) => {
                    // If both sides are linked paths, their links must be the same. In that case,
                    // compute the predicate based on their tails.
                    (l_link == r_link).then_some((l_link, constructor(l_tail, r_tail)))
                }
                None => Some((l_link, constructor(l_tail, r.clone()))),
            },
            None => split(r).map(|(r_link, r_tail)| (r_link, constructor(l.clone(), r_tail))),
        }
    }

    fn vector_distance_subselect_predicate(
        l: &PgColumnPath,
        r: &PgColumnPath,
        distance_function: &VectorDistanceFunction,
        comparator: &NumericComparator,
        comparator_path: &PgColumnPath,
    ) -> Option<(RelationLink, PgAbstractPredicate)> {
        let vd = |lhs, rhs, threshold| {
            AbstractPredicate::Extension(PgPredicateExtension::VectorDistance {
                lhs,
                rhs,
                distance_function: *distance_function,
                comparator: *comparator,
                threshold,
            })
        };

        match (split(l), split(r), split(comparator_path)) {
            (None, None, None) => None,
            (None, None, Some((c_link, c_tail))) => {
                Some((c_link, vd(l.clone(), r.clone(), c_tail)))
            }
            (None, Some((r_link, r_tail)), None) => {
                Some((r_link, vd(l.clone(), r_tail, comparator_path.clone())))
            }
            (None, Some((r_link, r_tail)), Some((c_link, c_tail))) => {
                (r_link == c_link).then_some((r_link, vd(l.clone(), r_tail, c_tail)))
            }
            (Some((l_link, l_tail)), None, None) => {
                Some((l_link, vd(l_tail, r.clone(), comparator_path.clone())))
            }
            (Some((l_link, l_tail)), None, Some((c_link, c_tail))) => {
                (l_link == c_link).then_some((l_link, vd(l_tail, r.clone(), c_tail)))
            }
            (Some((l_link, l_tail)), Some((r_link, r_tail)), None) => {
                (l_link == r_link).then_some((l_link, vd(l_tail, r_tail, comparator_path.clone())))
            }
            (Some((l_link, l_tail)), Some((r_link, r_tail)), Some((c_link, c_tail))) => {
                (l_link == r_link && r_link == c_link)
                    .then_some((l_link, vd(l_tail, r_tail, c_tail)))
            }
        }
    }

    fn logical_binary_op(
        l: &PgAbstractPredicate,
        r: &PgAbstractPredicate,
        constructor: impl Fn(Box<PgAbstractPredicate>, Box<PgAbstractPredicate>) -> PgAbstractPredicate,
    ) -> Option<(RelationLink, PgAbstractPredicate)> {
        attempt_subselect_predicate(l).and_then(|(l_link, l_path)| {
            attempt_subselect_predicate(r).and_then(|(r_link, r_path)| {
                (l_link == r_link)
                    .then_some((l_link, constructor(Box::new(l_path), Box::new(r_path))))
            })
        })
    }

    match predicate {
        AbstractPredicate::True | AbstractPredicate::False => None,
        AbstractPredicate::Eq(l, r) => binary_operator(l, r, AbstractPredicate::Eq),
        AbstractPredicate::Neq(l, r) => binary_operator(l, r, AbstractPredicate::Neq),
        AbstractPredicate::Lt(l, r) => binary_operator(l, r, AbstractPredicate::Lt),
        AbstractPredicate::Lte(l, r) => binary_operator(l, r, AbstractPredicate::Lte),
        AbstractPredicate::Gt(l, r) => binary_operator(l, r, AbstractPredicate::Gt),
        AbstractPredicate::Gte(l, r) => binary_operator(l, r, AbstractPredicate::Gte),
        AbstractPredicate::In(l, r) => binary_operator(l, r, AbstractPredicate::In),
        AbstractPredicate::StringLike(l, r, sens) => {
            binary_operator(l, r, |l, r| AbstractPredicate::StringLike(l, r, *sens))
        }
        AbstractPredicate::StringStartsWith(l, r) => {
            binary_operator(l, r, AbstractPredicate::StringStartsWith)
        }
        AbstractPredicate::StringEndsWith(l, r) => {
            binary_operator(l, r, AbstractPredicate::StringEndsWith)
        }
        AbstractPredicate::JsonContains(l, r) => {
            binary_operator(l, r, AbstractPredicate::JsonContains)
        }
        AbstractPredicate::JsonContainedBy(l, r) => {
            binary_operator(l, r, AbstractPredicate::JsonContainedBy)
        }
        AbstractPredicate::JsonMatchKey(l, r) => {
            binary_operator(l, r, AbstractPredicate::JsonMatchKey)
        }
        AbstractPredicate::JsonMatchAnyKey(l, r) => {
            binary_operator(l, r, AbstractPredicate::JsonMatchAnyKey)
        }
        AbstractPredicate::JsonMatchAllKeys(l, r) => {
            binary_operator(l, r, AbstractPredicate::JsonMatchAllKeys)
        }

        AbstractPredicate::Extension(PgPredicateExtension::VectorDistance {
            lhs,
            rhs,
            distance_function,
            comparator,
            threshold,
        }) => {
            vector_distance_subselect_predicate(lhs, rhs, distance_function, comparator, threshold)
        }

        AbstractPredicate::And(l, r) => logical_binary_op(l, r, AbstractPredicate::And),
        AbstractPredicate::Or(l, r) => logical_binary_op(l, r, AbstractPredicate::Or),
        AbstractPredicate::Not(p) => attempt_subselect_predicate(p)
            .map(|(p_link, p_path)| (p_link, AbstractPredicate::Not(Box::new(p_path)))),
        // An `EXISTS` finds its own rows, so it doesn't need a sub-select
        AbstractPredicate::Some { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::ExpressionBuilder;
    use crate::{
        CaseSensitivity, PgAbstractPredicate, PgColumnPath, sql_param_container::SQLParamContainer,
    };
    use exo_sql_core::physical_column::get_otm_relation_for_columns;
    use exo_sql_model::{AbstractPredicate, ColumnPath, PhysicalColumnPath};

    use crate::pg::Postgres;
    use crate::transform::transform_test_util::TestSetup;

    use multiplatform_test::multiplatform_test;

    use super::*;

    #[multiplatform_test]
    fn non_nested_predicate() {
        TestSetup::with_setup(
            |TestSetup {
                 database,
                 concerts_name_column,
                 ..
             }| {
                let abstract_predicate = AbstractPredicate::Eq(
                    ColumnPath::Physical(PhysicalColumnPath::leaf(concerts_name_column)),
                    ColumnPath::Param(SQLParamContainer::string("v1".to_string())),
                );

                {
                    let predicate = Postgres {}.to_predicate(
                        &abstract_predicate,
                        &SelectionLevel::TopLevel,
                        true,
                        &database,
                    );
                    assert_binding!(
                        predicate.to_sql(&database),
                        r#""concerts"."name" = $1"#,
                        "v1".to_string()
                    );
                }

                {
                    let predicate = Postgres {}.to_predicate(
                        &abstract_predicate,
                        &SelectionLevel::TopLevel,
                        false,
                        &database,
                    );
                    assert_binding!(
                        predicate.to_sql(&database),
                        r#""concerts"."name" = $1"#,
                        "v1".to_string()
                    );
                }
            },
        );
    }

    #[multiplatform_test]
    fn nested_op_predicate() {
        test_nested_op_predicate(AbstractPredicate::Eq, |l, r| format!("{l} = {r}"));
        test_nested_op_predicate(AbstractPredicate::Neq, |l, r| format!("{l} <> {r}"));
        test_nested_op_predicate(AbstractPredicate::Lt, |l, r| format!("{l} < {r}"));
        test_nested_op_predicate(AbstractPredicate::Lte, |l, r| format!("{l} <= {r}"));
        test_nested_op_predicate(AbstractPredicate::Gt, |l, r| format!("{l} > {r}"));
        test_nested_op_predicate(AbstractPredicate::Gte, |l, r| format!("{l} >= {r}"));
        test_nested_op_predicate(AbstractPredicate::In, |l, r| format!("{l} IN {r}"));

        test_nested_op_predicate(AbstractPredicate::StringStartsWith, |l, r| {
            format!("{l} LIKE {r} || '%'")
        });
        test_nested_op_predicate(AbstractPredicate::StringEndsWith, |l, r| {
            format!("{l} LIKE '%' || {r}")
        });
        test_nested_op_predicate(
            |l, r| AbstractPredicate::StringLike(l, r, CaseSensitivity::Insensitive),
            |l, r| format!("{l} ILIKE {r}"),
        );
        test_nested_op_predicate(
            |l, r| AbstractPredicate::StringLike(l, r, CaseSensitivity::Sensitive),
            |l, r| format!("{l} LIKE {r}"),
        );

        test_nested_op_predicate(AbstractPredicate::JsonContainedBy, |l, r| {
            format!("{l} <@ {r}")
        });
        test_nested_op_predicate(AbstractPredicate::JsonContains, |l, r| {
            format!("{l} @> {r}")
        });
        test_nested_op_predicate(AbstractPredicate::JsonMatchAllKeys, |l, r| {
            format!("{l} ?& {r}")
        });
        test_nested_op_predicate(AbstractPredicate::JsonMatchAnyKey, |l, r| {
            format!("{l} ?| {r}")
        });
        test_nested_op_predicate(AbstractPredicate::JsonMatchKey, |l, r| format!("{l} ? {r}"));
    }

    #[multiplatform_test]
    fn test_and() {
        TestSetup::with_setup(
            move |TestSetup {
                      database,
                      concerts_venue_id_column,
                      venues_name_column,
                      ..
                  }| {
                let abstract_predicate = AbstractPredicate::and(
                    AbstractPredicate::Eq(
                        ColumnPath::Physical(PhysicalColumnPath::leaf(concerts_venue_id_column)),
                        ColumnPath::Param(SQLParamContainer::i32(1)),
                    ),
                    AbstractPredicate::Eq(
                        ColumnPath::Physical(PhysicalColumnPath::from_columns(
                            vec![concerts_venue_id_column, venues_name_column],
                            &database,
                        )),
                        ColumnPath::Param(SQLParamContainer::string("v1".to_string())),
                    ),
                );

                {
                    let predicate = Postgres {}.to_predicate(
                        &abstract_predicate,
                        &SelectionLevel::TopLevel,
                        true,
                        &database,
                    );

                    assert_binding!(
                        predicate.to_sql(&database),
                        format!(r#"("concerts"."venue_id" = $1 AND "venues"."name" = $2)"#),
                        1,
                        "v1".to_string()
                    );
                }

                {
                    let predicate = Postgres {}.to_predicate(
                        &abstract_predicate,
                        &SelectionLevel::TopLevel,
                        false,
                        &database,
                    );

                    assert_binding!(
                        predicate.to_sql(&database),
                        format!(
                            r#"("concerts"."venue_id" = $1 AND "concerts"."venue_id" IN (SELECT "venues"."id" FROM "venues" WHERE "venues"."name" = $2))"#
                        ),
                        1,
                        "v1".to_string()
                    );
                }
            },
        );
    }

    #[multiplatform_test]
    fn some_through_one_to_many() {
        TestSetup::with_setup(
            |TestSetup {
                 database,
                 concerts_name_column,
                 concerts_venue_id_column,
                 ..
             }| {
                // Venues with a concert named "c1"
                let abstract_predicate = AbstractPredicate::Some {
                    relation: RelationId::OneToMany(
                        get_otm_relation_for_columns(&[concerts_venue_id_column], &database)
                            .unwrap(),
                    ),
                    body: Box::new(AbstractPredicate::Eq(
                        ColumnPath::Physical(PhysicalColumnPath::leaf(concerts_name_column)),
                        ColumnPath::Param(SQLParamContainer::string("c1".to_string())),
                    )),
                };

                for tables_supplied in [true, false] {
                    let predicate = Postgres {}.to_predicate(
                        &abstract_predicate,
                        &SelectionLevel::TopLevel,
                        tables_supplied,
                        &database,
                    );
                    assert_binding!(
                        predicate.to_sql(&database),
                        r#"EXISTS (SELECT '1' FROM "concerts" AS "concerts$exists1" WHERE ("concerts$exists1"."venue_id" = "venues"."id" AND "concerts$exists1"."name" = $1))"#,
                        "c1".to_string()
                    );
                }
            },
        );
    }

    #[multiplatform_test]
    fn negated_some_through_self_relation_with_outer_path() {
        TestSetup::with_setup(
            |TestSetup {
                 database,
                 venues_name_column,
                 venues_parent_venue_id_column,
                 ..
             }| {
                // Venues without a child venue of the same name: the child venue's table is
                // aliased, so the body can refer to both venues
                let abstract_predicate = !AbstractPredicate::Some {
                    relation: RelationId::OneToMany(
                        get_otm_relation_for_columns(&[venues_parent_venue_id_column], &database)
                            .unwrap(),
                    ),
                    body: Box::new(AbstractPredicate::Eq(
                        ColumnPath::Physical(PhysicalColumnPath::leaf(venues_name_column)),
                        ColumnPath::Outer {
                            depth: 1,
                            path: PhysicalColumnPath::leaf(venues_name_column),
                        },
                    )),
                };

                let predicate = Postgres {}.to_predicate(
                    &abstract_predicate,
                    &SelectionLevel::TopLevel,
                    true,
                    &database,
                );
                assert_binding!(
                    predicate.to_sql(&database),
                    r#"NOT(EXISTS (SELECT '1' FROM "venues" AS "venues$exists1" WHERE ("venues$exists1"."parent_venue_id" = "venues"."id" AND "venues$exists1"."name" = "venues"."name")))"#
                );
            },
        );
    }

    fn test_nested_op_predicate<OP>(op: OP, op_combinator: fn(&str, &str) -> String)
    where
        OP: Clone + Fn(PgColumnPath, PgColumnPath) -> PgAbstractPredicate,
    {
        for literal_on_the_right in [true, false] {
            let op = op.clone();
            TestSetup::with_setup(
                move |TestSetup {
                          database,
                          concerts_venue_id_column,
                          venues_name_column,
                          ..
                      }| {
                    let physical_column = ColumnPath::Physical(PhysicalColumnPath::from_columns(
                        vec![concerts_venue_id_column, venues_name_column],
                        &database,
                    ));
                    let literal_column =
                        ColumnPath::Param(SQLParamContainer::string("v1".to_string()));

                    let abstract_predicate = if literal_on_the_right {
                        op(physical_column, literal_column)
                    } else {
                        op(literal_column, physical_column)
                    };

                    let predicate_stmt = if literal_on_the_right {
                        op_combinator(r#""venues"."name""#, "$1")
                    } else {
                        op_combinator("$1", r#""venues"."name""#)
                    };

                    {
                        let predicate = Postgres {}.to_predicate(
                            &abstract_predicate,
                            &SelectionLevel::TopLevel,
                            true,
                            &database,
                        );
                        assert_binding!(
                            predicate.to_sql(&database),
                            predicate_stmt,
                            "v1".to_string()
                        );
                    }

                    {
                        let predicate = Postgres {}.to_predicate(
                            &abstract_predicate,
                            &SelectionLevel::TopLevel,
                            false,
                            &database,
                        );
                        let stmt = format!(
                            r#""concerts"."venue_id" IN (SELECT "venues"."id" FROM "venues" WHERE {predicate_stmt})"#
                        );
                        assert_binding!(predicate.to_sql(&database), stmt, "v1".to_string());
                    }
                },
            );
        }
    }
}
