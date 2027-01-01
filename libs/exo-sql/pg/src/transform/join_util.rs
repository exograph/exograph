// Copyright Exograph, Inc. All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file at the root of this repository.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

use crate::Column;
use crate::core::{ConcretePredicate, join::LeftJoin, table::Table};
use exo_sql_core::{Database, TableId};
use exo_sql_model::selection_level::SelectionLevel;
use exo_sql_model::{PhysicalColumnPath, column_path::ColumnPathLink};

use crate::transform::table_dependency::{DependencyLink, TableDependency};

/// Compute the join needed to access the leaf columns of a list of column paths. Will return a
/// `Table::Physical` if there are no dependencies to join otherwise a `Table::Join`.
pub fn compute_join(
    table_id: TableId,
    paths_list: &[PhysicalColumnPath],
    selection_level: &SelectionLevel,
    database: &Database,
) -> Table {
    /// Recursively build the join tree.
    fn from_dependency(
        dependency: TableDependency,
        selection_level: &SelectionLevel,
        database: &Database,
        table_alias: Option<String>,
        path_alias: Option<&str>,
    ) -> Table {
        let table = Table::physical(dependency.table_id, table_alias.clone());
        dependency.dependencies.into_iter().fold(
            table,
            |acc, DependencyLink { link, dependency }| {
                let ColumnPathLink::Relation(link) = link else {
                    unreachable!("Unexpected leaf in dependency link")
                };

                // Apply the selection prefix only once, even for nested joins.
                let child_path = link.path_alias(path_alias);
                let child_alias =
                    selection_level.alias((link.linked_table_id, child_path.clone()), database);
                let join_predicate =
                    link.column_pairs
                        .iter()
                        .fold(ConcretePredicate::True, |acc, pair| {
                            ConcretePredicate::and(
                                acc,
                                ConcretePredicate::Eq(
                                    Column::physical(pair.self_column_id, table_alias.clone()),
                                    Column::physical(
                                        pair.foreign_column_id,
                                        Some(child_alias.clone()),
                                    ),
                                ),
                            )
                        });
                let child = from_dependency(
                    dependency,
                    selection_level,
                    database,
                    Some(child_alias),
                    child_path.as_deref(),
                );
                Table::Join(Box::new(LeftJoin::new(acc, child, join_predicate)))
            },
        )
    }

    let table_tree = TableDependency::from_column_path(paths_list).unwrap_or(TableDependency {
        table_id,
        dependencies: vec![],
    });

    let root_alias = selection_level.self_referencing_table_alias(table_id, database);
    from_dependency(table_tree, selection_level, database, root_alias, None)
}

#[cfg(test)]
mod tests {
    use crate::ExpressionBuilder;
    use exo_sql_core::PhysicalColumnPath;
    use exo_sql_model::selection_level::SelectionLevel;

    use crate::transform::transform_test_util::TestSetup;

    use multiplatform_test::multiplatform_test;

    #[multiplatform_test]
    fn single_level_join() {
        TestSetup::with_setup(
            |TestSetup {
                 database,
                 concerts_table,
                 concerts_venue_id_column,
                 venues_name_column,
                 ..
             }| {
                // (concert.venue_id, venue.id) -> (venue.name, None)
                let concert_venue_name_path = PhysicalColumnPath::from_columns(
                    vec![concerts_venue_id_column, venues_name_column],
                    &database,
                );

                let join = super::compute_join(
                    concerts_table,
                    &[concert_venue_name_path],
                    &SelectionLevel::TopLevel,
                    &database,
                );

                assert_binding!(
                    join.to_sql(&database),
                    r#""concerts" LEFT JOIN "venues" ON "concerts"."venue_id" = "venues"."id""#
                );
            },
        )
    }

    #[multiplatform_test]
    fn multi_level_join() {
        TestSetup::with_setup(
            |TestSetup {
                 database,
                 concerts_table,

                 concerts_venue_id_column,

                 concert_artists_concert_id_column,
                 concert_artists_artist_id_column,

                 artists_name_column,
                 artists_address_id_column,

                 addresses_city_column,

                 venues_name_column,
                 ..
             }| {
                // (concert.id, concert_artists.concert_id) -> (concert_artists.artist_id, artists.id) -> (artists.name, None)
                let concert_ca_artist_name_path = PhysicalColumnPath::from_columns(
                    vec![
                        concert_artists_concert_id_column,
                        concert_artists_artist_id_column,
                        artists_name_column,
                    ],
                    &database,
                );

                // (concert.id, concert_artists.concert_id) -> (concert_artists.artist_id, artists.id) -> (artists.address_id, address.id) -> (address.city, None)
                let concert_ca_artist_address_path = PhysicalColumnPath::from_columns(
                    vec![
                        concert_artists_concert_id_column,
                        concert_artists_artist_id_column,
                        artists_address_id_column,
                        addresses_city_column,
                    ],
                    &database,
                );

                // (concert.venue_id, venue.id) -> (venue.name, None)
                let concert_venue_path = PhysicalColumnPath::from_columns(
                    vec![concerts_venue_id_column, venues_name_column],
                    &database,
                );

                let join = super::compute_join(
                    concerts_table,
                    &[
                        concert_ca_artist_name_path,
                        concert_ca_artist_address_path,
                        concert_venue_path,
                    ],
                    &SelectionLevel::TopLevel,
                    &database,
                );

                assert_binding!(
                    join.to_sql(&database),
                    r#""concerts" LEFT JOIN "concert_artists" LEFT JOIN "artists" LEFT JOIN "addresses" AS "artists$addresses" ON "artists"."address_id" = "artists$addresses"."id" ON "concert_artists"."artist_id" = "artists"."id" ON "concerts"."id" = "concert_artists"."concert_id" LEFT JOIN "venues" ON "concerts"."venue_id" = "venues"."id""#
                );
            },
        )
    }
}
