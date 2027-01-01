// Copyright Exograph, Inc. All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file at the root of this repository.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

//! Evaluate the same predicate as the SQL generator, directly on the fixture rows.

use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use exo_sql_model::evaluation::{Comparison, EvaluationContext, evaluate};
use exo_sql_pg::{
    AbstractPredicate, AbstractSelect, AliasedSelectionElement, ColumnId, Database, PgColumnPath,
    PgExtension, PgPredicateExtension, SQLParamContainer, Selection, SelectionElement, TableId,
};
use serde_json::Value;
use tokio_postgres::Client;

use crate::assertion::row_to_json;

pub(crate) struct FixtureRows<'a> {
    pub(crate) database: &'a Database,
    pub(crate) tables: &'a HashMap<TableId, Vec<Value>>,
}

/// Build an unpaginated primary-key query and compute its expected result independently.
/// A fixture's original projection may hide the difference between two matching rows.
pub(crate) async fn predicate_check(
    client: &Client,
    database: &Database,
    table_id: TableId,
    predicate: AbstractPredicate<PgExtension>,
) -> Result<(AbstractSelect<PgExtension>, Value)> {
    let keys = database.get_pk_column_ids(table_id);
    ensure!(
        !keys.is_empty(),
        "Checking the predicate requires a primary key on {}",
        database.get_table(table_id).name.sql_name()
    );

    let mut tables = HashMap::new();
    for (id, table) in database.tables().iter() {
        let name = table.name.sql_name();
        let rows = client
            .query(&format!("SELECT * FROM {name}"), &[])
            .await
            .with_context(|| format!("Failed to read fixture table {name}"))?;
        tables.insert(
            id,
            rows.iter()
                .map(row_to_json)
                .collect::<Result<Vec<_>>>()
                .with_context(|| format!("Failed to decode fixture table {name}"))?,
        );
    }

    let context = FixtureRows {
        database,
        tables: &tables,
    };
    let expected = context
        .rows(table_id)
        .into_iter()
        .filter(|row| evaluate(&predicate, row, &context, database) == Some(true))
        .map(|row| {
            Value::Object(
                keys.iter()
                    .map(|key| {
                        let name = &key.get_column(database).name;
                        (name.clone(), row[name].clone())
                    })
                    .collect(),
            )
        })
        .collect();

    let selection = keys
        .into_iter()
        .map(|key| {
            AliasedSelectionElement::new(
                key.get_column(database).name.clone(),
                SelectionElement::Physical(key),
            )
        })
        .collect();

    let select = AbstractSelect {
        table_id,
        selection: Selection::Seq(selection),
        predicate,
        order_by: None,
        offset: None,
        limit: None,
    };
    Ok((select, Value::Array(expected)))
}

impl<'a> EvaluationContext<PgExtension> for FixtureRows<'a> {
    type Row = &'a Value;
    type Value = Value;

    fn rows(&self, table_id: TableId) -> Vec<Self::Row> {
        self.tables[&table_id].iter().collect()
    }

    fn column_value(&self, row: &Self::Row, column_id: ColumnId) -> Option<Value> {
        let value = &row[&column_id.get_column(self.database).name];
        (!value.is_null()).then(|| value.clone())
    }

    // These are the parameter types emitted by the .sqltest parser.
    fn param_value(&self, param: &SQLParamContainer) -> Option<Value> {
        let param = param.param();
        let value = param.param.as_any();
        if let Some(v) = value.downcast_ref::<i32>() {
            Some(Value::from(*v))
        } else if let Some(v) = value.downcast_ref::<i64>() {
            Some(Value::from(*v))
        } else if let Some(v) = value.downcast_ref::<f64>() {
            Some(Value::from(*v))
        } else if let Some(v) = value.downcast_ref::<String>() {
            Some(Value::from(v.clone()))
        } else if let Some(v) = value.downcast_ref::<bool>() {
            Some(Value::from(*v))
        } else {
            panic!("Unexpected parameter type: {:?}", param.param_type)
        }
    }

    fn bool_value(&self, value: bool) -> Value {
        Value::Bool(value)
    }

    fn compare(&self, op: Comparison, lhs: &Value, rhs: &Value) -> Option<bool> {
        let order = match (lhs, rhs) {
            (Value::Number(l), Value::Number(r)) => match (l.as_i64(), r.as_i64()) {
                // Converting two BIGINTs to f64 would collapse adjacent values above 2^53.
                (Some(l), Some(r)) => l.cmp(&r),
                _ => l.as_f64()?.partial_cmp(&r.as_f64()?)?,
            },
            (Value::String(l), Value::String(r)) => l.cmp(r),
            (Value::Bool(l), Value::Bool(r)) => l.cmp(r),
            _ => panic!("Cannot compare {lhs} with {rhs}"),
        };
        Some(match op {
            Comparison::Eq => order.is_eq(),
            Comparison::Neq => order.is_ne(),
            Comparison::Lt => order.is_lt(),
            Comparison::Lte => order.is_le(),
            Comparison::Gt => order.is_gt(),
            Comparison::Gte => order.is_ge(),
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
