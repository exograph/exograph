use exo_sql_pg::{
    ColumnId, ColumnPathLink, Database, ManyToOne, ManyToOneId, OneToManyId, PhysicalColumnPath,
    RelationColumnPair, RelationId, SchemaObjectName, TableId,
};

/// A table as named in a FROM clause, using its alias when present.
#[derive(Clone)]
pub(crate) struct Scope {
    pub name: String,
    pub table_id: TableId,
}

impl Scope {
    pub(crate) fn new(
        database: &Database,
        table: &str,
        alias: Option<&str>,
    ) -> Result<Self, String> {
        let table_id = database
            .get_table_id(&SchemaObjectName::new(table, None))
            .ok_or_else(|| format!("Unknown table in FROM: {table}"))?;
        Ok(Self {
            name: alias.unwrap_or(table).to_string(),
            table_id,
        })
    }
}

/// Resolve a path such as `c.venue_id.name` and return its depth relative to the
/// innermost scope. Two aliases of the same table can refer to different rows.
pub(crate) fn resolve_column_path(
    scopes: &[Scope],
    segments: &[String],
    database: &Database,
) -> Result<(usize, PhysicalColumnPath), String> {
    let (depth, table_id, segments) = match segments {
        [] => return Err("A path needs a column".to_string()),
        [_] => (
            0,
            scopes.last().ok_or("Missing FROM clause")?.table_id,
            segments,
        ),
        [name, rest @ ..] => {
            let (depth, scope) = scopes
                .iter()
                .rev()
                .enumerate()
                .find(|(_, scope)| scope.name == *name)
                .ok_or_else(|| format!("Unknown table or alias: {name}"))?;
            (depth, scope.table_id, rest)
        }
    };

    let mut current_table_id = table_id;
    let mut links = Vec::new();

    for (i, segment) in segments.iter().enumerate() {
        let is_last = i == segments.len() - 1;

        if is_last {
            let column_id = resolve_column_id(current_table_id, segment, database)?;
            links.push(ColumnPathLink::Leaf(column_id));
        } else {
            let relation = find_mto_relation(database, current_table_id, segment)?;
            links.push(relation.column_path_link());
            current_table_id = relation.linked_table_id;
        }
    }

    let mut path = PhysicalColumnPath::init(links.remove(0));
    for link in links {
        path = path.push(link);
    }

    Ok((depth, path))
}

/// Find the one relation whose complete key appears in the given equalities.
/// Other comparisons between the rows (e.g. child.name = parent.name) are filters.
pub(crate) fn resolve_relation(
    equalities: &[RelationColumnPair],
    database: &Database,
) -> Result<RelationId, String> {
    let mut matches = database
        .relations
        .iter()
        .enumerate()
        .flat_map(|(index, relation)| {
            let id = ManyToOneId(index);
            let pairs = &relation.column_pairs;
            [
                pairs
                    .iter()
                    .all(|p| equalities.contains(p))
                    .then_some(RelationId::ManyToOne(id)),
                pairs
                    .iter()
                    .all(|p| equalities.contains(&p.flipped()))
                    .then_some(RelationId::OneToMany(OneToManyId(id))),
            ]
            .into_iter()
            .flatten()
        });
    let relation = matches
        .next()
        .ok_or("No relation matches the column pairs")?;
    if matches.next().is_some() {
        return Err("Multiple relations match the column pairs".to_string());
    }
    Ok(relation)
}

/// Find a ManyToOne relation by matching the segment against the FK column name
/// on the current table. E.g., `venue_id` matches the relation whose self column is `venue_id`.
fn find_mto_relation(
    database: &Database,
    current_table_id: TableId,
    segment: &str,
) -> Result<ManyToOne, String> {
    let table = database.get_table(current_table_id);

    for relation in &database.relations {
        if relation.self_table_id != current_table_id {
            continue;
        }

        let fk_column_name = relation
            .column_pairs
            .iter()
            .map(|pair| {
                table.columns[pair.self_column_id.column_index]
                    .name
                    .as_str()
            })
            .next();

        if fk_column_name == Some(segment) {
            return Ok(relation.clone());
        }
    }

    Err(format!(
        "No relation '{segment}' found on table '{:?}'",
        table.name
    ))
}

pub(crate) fn resolve_column_id(
    table_id: TableId,
    column_name: &str,
    database: &Database,
) -> Result<ColumnId, String> {
    database
        .get_column_id(table_id, column_name)
        .ok_or_else(|| {
            let table = database.get_table(table_id);
            format!(
                "Unknown column '{}' on table '{:?}'",
                column_name, table.name
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use exo_sql_pg::test_database_builder::*;

    fn test_db() -> Database {
        DatabaseBuilder::new()
            .table("venues", vec![pk("id"), string("name")])
            .table(
                "concerts",
                vec![
                    pk("id"),
                    string("name"),
                    fk("venue_id", "venues", "id", "venue_fk"),
                ],
            )
            .build()
    }

    #[test]
    fn test_resolve_simple_column() {
        let db = test_db();

        let segments: Vec<String> = ["concerts", "id"].iter().map(|s| s.to_string()).collect();
        let scopes = [Scope::new(&db, "concerts", None).unwrap()];
        let (depth, path) = resolve_column_path(&scopes, &segments, &db).unwrap();
        assert_eq!(depth, 0);

        let table = db.get_table(path.lead_table_id());
        assert_eq!(table.name.name, "concerts");
        assert_eq!(path.leaf_column().get_column(&db).name, "id");
    }

    #[test]
    fn test_resolve_nested_relation() {
        let db = test_db();

        let segments: Vec<String> = ["concerts", "venue_id", "name"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let scopes = [Scope::new(&db, "concerts", None).unwrap()];
        let (depth, path) = resolve_column_path(&scopes, &segments, &db).unwrap();
        assert_eq!(depth, 0);

        let table = db.get_table(path.lead_table_id());
        assert_eq!(table.name.name, "concerts");
        assert_eq!(path.leaf_column().get_column(&db).name, "name");
        assert_eq!(
            db.get_table(path.leaf_column().table_id).name.name,
            "venues"
        );
    }

    #[test]
    fn test_resolve_table_aliases() {
        let db = test_db();
        let scopes = [
            Scope::new(&db, "venues", Some("child")).unwrap(),
            Scope::new(&db, "venues", Some("parent")).unwrap(),
            Scope::new(&db, "venues", Some("child")).unwrap(),
        ];
        let resolve = |parts: &[&str]| {
            let segments = parts.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            resolve_column_path(&scopes, &segments, &db).map(|(depth, _)| depth)
        };
        assert_eq!(resolve(&["parent", "name"]), Ok(1));
        assert_eq!(resolve(&["child", "name"]), Ok(0));
        assert_eq!(resolve(&["name"]), Ok(0));
        assert!(resolve(&["venues", "name"]).is_err());
    }

    #[test]
    fn test_resolve_self_relation_with_another_equality() {
        let db = DatabaseBuilder::new()
            .table(
                "venues",
                vec![
                    pk("id"),
                    string("name"),
                    fk("parent_id", "venues", "id", "parent_fk"),
                ],
            )
            .build();
        let table_id = Scope::new(&db, "venues", None).unwrap().table_id;
        let column = |name| resolve_column_id(table_id, name, &db).unwrap();
        let key = RelationColumnPair {
            self_column_id: column("id"),
            foreign_column_id: column("parent_id"),
        };
        let filter = RelationColumnPair {
            self_column_id: column("name"),
            foreign_column_id: column("name"),
        };
        let RelationId::OneToMany(id) = resolve_relation(&[filter, key], &db).unwrap() else {
            panic!("Expected a one-to-many relation");
        };
        assert_eq!(id.deref(&db).column_pairs, vec![key]);
        assert!(resolve_relation(&[filter], &db).is_err());
        assert!(resolve_relation(&[key, key.flipped()], &db).is_err());
    }

    #[test]
    fn test_resolve_composite_relation() {
        let mut db = DatabaseBuilder::new()
            .table("venues", vec![pk("id"), pk("region")])
            .table("concerts", vec![pk("id"), int("venue_id"), int("region")])
            .build();
        let venues = Scope::new(&db, "venues", None).unwrap().table_id;
        let concerts = Scope::new(&db, "concerts", None).unwrap().table_id;
        let pair = |from, to| RelationColumnPair {
            self_column_id: resolve_column_id(concerts, from, &db).unwrap(),
            foreign_column_id: resolve_column_id(venues, to, &db).unwrap(),
        };
        let id = pair("venue_id", "id");
        let region = pair("region", "region");
        db.relations.push(ManyToOne::new(vec![id, region], None));

        assert!(resolve_relation(&[id], &db).is_err());
        let RelationId::ManyToOne(relation_id) = resolve_relation(&[region, id], &db).unwrap()
        else {
            panic!("Expected a many-to-one relation");
        };
        let relation = relation_id.deref(&db);
        assert_eq!(relation.self_table_id, concerts);
        assert_eq!(relation.linked_table_id, venues);
        assert_eq!(relation.column_pairs, vec![id, region]);
    }
}
