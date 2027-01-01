use exo_sql_model::evaluation::{Comparison, EvaluationContext, evaluate};
use exo_sql_pg::test_database_builder::*;
use exo_sql_pg::{
    ColumnId, Database, ManyToOne, PgColumnPath, PgExtension, PgPredicateExtension,
    RelationColumnPair, SQLParamContainer, SchemaObjectName, TableId, get_mto_relation_for_columns,
    get_otm_relation_for_columns,
};
use serde_json::{Value, json};

use crate::query_parser::parse_query;

// Evaluate the parsed predicate on each input row without generating or executing SQL.
struct TestRows {
    database: Database,
    tables: Value,
}

impl TestRows {
    fn results(&self, query: &str) -> Vec<Option<bool>> {
        let select = parse_query(query, &[], &self.database).unwrap();
        self.rows(select.table_id)
            .iter()
            .map(|row| evaluate(&select.predicate, row, self, &self.database))
            .collect()
    }
}

impl EvaluationContext<PgExtension> for TestRows {
    type Row = Value;
    type Value = Value;

    fn rows(&self, table_id: TableId) -> Vec<Value> {
        let table = self.database.get_table(table_id);
        self.tables[&table.name.name].as_array().unwrap().clone()
    }

    fn column_value(&self, row: &Value, column: ColumnId) -> Option<Value> {
        let value = row.get(&column.get_column(&self.database).name).unwrap();
        (!value.is_null()).then(|| value.clone())
    }

    fn param_value(&self, param: &SQLParamContainer) -> Option<Value> {
        let param = param.param();
        let value = param.param.as_any();
        if let Some(number) = value.downcast_ref::<i32>() {
            Some(Value::from(*number))
        } else if let Some(text) = value.downcast_ref::<String>() {
            Some(Value::from(text.clone()))
        } else {
            panic!("Unexpected parameter type: {:?}", param.param_type)
        }
    }

    fn bool_value(&self, value: bool) -> Value {
        Value::Bool(value)
    }

    fn compare(&self, op: Comparison, lhs: &Value, rhs: &Value) -> Option<bool> {
        Some(match op {
            Comparison::Eq => lhs == rhs,
            Comparison::Neq => lhs != rhs,
            _ => panic!("Unexpected comparison: {op:?}"),
        })
    }

    fn extension(
        &self,
        _: &PgPredicateExtension<PgColumnPath>,
        _: &dyn Fn(&PgColumnPath) -> Option<Value>,
    ) -> Option<bool> {
        panic!("Unexpected predicate extension")
    }
}

#[test]
fn test_some_through_composite_primary_key() {
    let mut database = DatabaseBuilder::new()
        .table("concerts", vec![pk("id")])
        .table("artists", vec![pk("id"), string("name")])
        .table(
            "concert_artists",
            vec![
                fk("concert_id", "concerts", "id", "concert_fk"),
                fk("artist_id", "artists", "id", "artist_fk"),
            ],
        )
        .build();
    let links = database
        .get_table_id(&SchemaObjectName::new("concert_artists", None))
        .unwrap();
    for column in database.get_column_ids(links) {
        database.get_column_mut(column).is_pk = true;
    }
    let rows = TestRows {
        database,
        tables: json!({
            "concerts": [{"id": 1}, {"id": 2}, {"id": 3}],
            "artists": [{"id": 1, "name": "Alice"}, {"id": 2, "name": "Bob"}],
            "concert_artists": [
                {"concert_id": 1, "artist_id": 1},
                {"concert_id": 1, "artist_id": 2},
                {"concert_id": 2, "artist_id": 1}
            ]
        }),
    };
    assert_eq!(
        rows.results(
            "select id from concerts where exists (select 1 from concert_artists as ca
            where ca.concert_id = concerts.id and ca.artist_id.name = 'Bob')"
        ),
        [Some(true), Some(false), Some(false)]
    );

    let db = &rows.database;
    let artist_id = db.get_column_id(links, "artist_id").unwrap();
    let forward = get_mto_relation_for_columns(&[artist_id], db)
        .unwrap()
        .deref(db);
    let reverse = get_otm_relation_for_columns(&[artist_id], db)
        .unwrap()
        .deref(db);
    assert!(!forward.column_path_link().is_one_to_many(db));
    assert!(reverse.column_path_link().is_one_to_many(db));
}

#[test]
fn test_null_comparisons_and_boolean_logic() {
    let rows = TestRows {
        database: DatabaseBuilder::new()
            .table("items", vec![pk("id"), int("score")])
            .build(),
        tables: json!({"items": [{"id": 1, "score": null}, {"id": 2, "score": 1}]}),
    };
    for (condition, expected) in [
        ("score = 1", [None, Some(true)]),
        ("not (score = 1)", [None, Some(false)]),
        ("score = 1 and id = 2", [Some(false), Some(true)]),
        ("score = 1 or id = 1", [Some(true), Some(true)]),
        ("score = null", [Some(true), Some(false)]),
        ("null <> score", [Some(false), Some(true)]),
    ] {
        assert_eq!(
            rows.results(&format!("select id from items where {condition}")),
            expected,
            "{condition}"
        );
    }
}

#[test]
fn test_composite_foreign_key_requires_every_column() {
    let mut database = DatabaseBuilder::new()
        .table("venues", vec![pk("id"), pk("region")])
        .table("concerts", vec![pk("id"), int("venue_id"), int("region")])
        .build();
    let venues = database
        .get_table_id(&SchemaObjectName::new("venues", None))
        .unwrap();
    let concerts = database
        .get_table_id(&SchemaObjectName::new("concerts", None))
        .unwrap();
    let pair = |from, to| RelationColumnPair {
        self_column_id: database.get_column_id(concerts, from).unwrap(),
        foreign_column_id: database.get_column_id(venues, to).unwrap(),
    };
    let pairs = vec![pair("venue_id", "id"), pair("region", "region")];
    database.relations.push(ManyToOne::new(pairs, None));
    let rows = TestRows {
        database,
        tables: json!({
            "venues": [{"id": 1, "region": 1}, {"id": 1, "region": 2}, {"id": 2, "region": 1}],
            "concerts": [{"id": 1, "venue_id": 1, "region": 1}, {"id": 2, "venue_id": 2, "region": null}]
        }),
    };
    assert_eq!(
        rows.results(
            "select id from venues where exists (select 1 from concerts as c
            where c.region = venues.region and c.venue_id = venues.id)"
        ),
        [Some(true), Some(false), Some(false)]
    );
}

#[test]
fn test_nested_some_can_compare_with_the_outermost_row() {
    let rows = TestRows {
        database: DatabaseBuilder::new()
            .table(
                "employees",
                vec![pk("id"), fk("manager_id", "employees", "id", "manager_fk")],
            )
            .build(),
        tables: json!({"employees": [
            {"id": 1, "manager_id": null},
            {"id": 2, "manager_id": 1},
            {"id": 3, "manager_id": 2},
            {"id": 4, "manager_id": 2}
        ]}),
    };
    // Only employees 3 and 4 have a peer under the same manager.
    assert_eq!(
        rows.results(
            "select id from employees where exists (select 1 from employees as manager
            where manager.id = employees.manager_id and exists (select 1 from employees as peer
            where peer.manager_id = manager.id and peer.id <> employees.id))"
        ),
        [Some(false), Some(false), Some(true), Some(true)]
    );
}

#[test]
fn test_negation_inside_and_outside_some() {
    let rows = TestRows {
        database: DatabaseBuilder::new()
            .table(
                "venues",
                vec![
                    pk("id"),
                    string("name"),
                    fk("parent_id", "venues", "id", "parent_fk"),
                ],
            )
            .build(),
        tables: json!({"venues": [
            {"id": 1, "name": "Hall", "parent_id": null},
            {"id": 2, "name": "Hall", "parent_id": 1},
            {"id": 3, "name": "Annex", "parent_id": 1},
            {"id": 4, "name": null, "parent_id": 2}
        ]}),
    };
    // Venue 1 has both a matching and a different child. An unknown comparison
    // for venue 2's child cannot satisfy either body.
    assert_eq!(
        rows.results(
            "select id from venues where not exists (select 1 from venues as child
            where child.parent_id = venues.id and child.name = venues.name)"
        ),
        [Some(false), Some(true), Some(true), Some(true)]
    );
    assert_eq!(
        rows.results(
            "select id from venues where exists (select 1 from venues as child
            where child.parent_id = venues.id and child.name <> venues.name)"
        ),
        [Some(true), Some(false), Some(false), Some(false)]
    );
}
