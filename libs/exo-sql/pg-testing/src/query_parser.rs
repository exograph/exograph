use exo_sql_pg::{
    AbstractPredicate, AbstractSelect, AliasedSelectionElement, ColumnPath, ColumnPathLink,
    Database, Limit, Offset, Ordering, PgExtension, PhysicalColumnPath, RelationColumnPair,
    SQLParamContainer, Selection, SelectionCardinality, SelectionElement,
};

use sqlparser::ast::{self, Expr, OrderByKind, SelectItem, SetExpr, Statement, Value};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;

use crate::column_path_resolver::{
    Scope, resolve_column_id, resolve_column_path, resolve_relation,
};

/// Parse an abstract SQL statement into an AbstractSelect<PgExtension>.
///
/// Supported syntax:
///   select <columns> from <table> [where <predicate>] [order by <ordering>] [limit <n>] [offset <n>]
///
/// Column paths use dot-notation: `concerts.id`, `concerts.venue_id.name`
pub(crate) fn parse_query(
    sql: &str,
    params: &[serde_json::Value],
    database: &Database,
) -> Result<AbstractSelect<PgExtension>, String> {
    let dialect = GenericDialect {};
    let statements =
        Parser::parse_sql(&dialect, sql).map_err(|e| format!("SQL parse error: {e}"))?;

    let stmt = statements.into_iter().next().ok_or("Empty SQL statement")?;

    match stmt {
        Statement::Query(query) => parse_select_query(*query, params, database),
        other => Err(format!("Expected SELECT query, got: {other}")),
    }
}

fn parse_select_query(
    query: ast::Query,
    params: &[serde_json::Value],
    database: &Database,
) -> Result<AbstractSelect<PgExtension>, String> {
    let body = match *query.body {
        SetExpr::Select(select) => *select,
        other => return Err(format!("Expected SELECT, got: {other}")),
    };

    let scopes = [resolve_scope(&body.from, database)?];
    let selection = parse_selection(&body.projection, &scopes, database)?;

    let predicate = match body.selection {
        Some(expr) => parse_predicate(&expr, &scopes, params, database)?,
        None => AbstractPredicate::True,
    };

    let order_by = match query.order_by {
        Some(order_by) => match order_by.kind {
            OrderByKind::Expressions(exprs) => Some(parse_order_by(&exprs, &scopes, database)?),
            OrderByKind::All(_) => return Err("ORDER BY ALL not supported".to_string()),
        },
        None => None,
    };

    let (limit, offset) = match query.limit_clause {
        Some(ast::LimitClause::LimitOffset {
            limit: limit_expr,
            offset: offset_expr,
            ..
        }) => {
            let limit = limit_expr
                .map(|expr| parse_i64_expr(&expr, "LIMIT"))
                .transpose()?
                .map(Limit);

            let offset = offset_expr
                .map(|o| parse_i64_expr(&o.value, "OFFSET"))
                .transpose()?
                .map(Offset);

            (limit, offset)
        }
        Some(_) => return Err("Unsupported LIMIT clause syntax".to_string()),
        None => (None, None),
    };

    Ok(AbstractSelect {
        table_id: scopes[0].table_id,
        selection,
        predicate,
        order_by,
        offset,
        limit,
    })
}

fn parse_i64_expr(expr: &Expr, context: &str) -> Result<i64, String> {
    match expr {
        Expr::Value(ast::ValueWithSpan {
            value: Value::Number(n, _),
            ..
        }) => n
            .parse::<i64>()
            .map_err(|e| format!("Invalid {context}: {e}")),
        other => Err(format!("Expected numeric {context}, got: {other}")),
    }
}

fn resolve_scope(from: &[ast::TableWithJoins], database: &Database) -> Result<Scope, String> {
    let table_ref = from.first().ok_or("Missing FROM clause")?;

    match &table_ref.relation {
        ast::TableFactor::Table { name, alias, .. } => Scope::new(
            database,
            &name.to_string(),
            alias.as_ref().map(|alias| alias.name.value.as_str()),
        ),
        other => Err(format!("Unsupported FROM clause: {other}")),
    }
}

fn parse_selection(
    projection: &[SelectItem],
    scopes: &[Scope],
    database: &Database,
) -> Result<Selection<PgExtension>, String> {
    let has_json_fn = projection.iter().any(|item| {
        let expr = match item {
            SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => e,
            _ => return false,
        };
        is_json_function(expr)
    });

    let mut elements = Vec::new();

    for item in projection {
        match item {
            SelectItem::UnnamedExpr(expr) => {
                let (alias, element) = parse_selection_expr(expr, scopes, database)?;
                elements.push(AliasedSelectionElement::new(alias, element));
            }
            SelectItem::ExprWithAlias { expr, alias } => {
                let (_, element) = parse_selection_expr(expr, scopes, database)?;
                elements.push(AliasedSelectionElement::new(alias.value.clone(), element));
            }
            other => return Err(format!("Unsupported SELECT item: {other}")),
        }
    }

    if has_json_fn {
        Ok(Selection::Json(elements, SelectionCardinality::Many))
    } else {
        Ok(Selection::Seq(elements))
    }
}

fn is_json_function(expr: &Expr) -> bool {
    matches!(expr, Expr::Function(f) if {
        let name = f.name.to_string().to_lowercase();
        name == "json_object" || name == "json_agg"
    })
}

/// Resolve an identifier to its name, scope depth and physical path.
/// Works for both `CompoundIdentifier` (table.column) and plain `Identifier`.
fn resolve_expr_to_physical_path(
    expr: &Expr,
    scopes: &[Scope],
    database: &Database,
) -> Result<(String, usize, PhysicalColumnPath), String> {
    let segments = match expr {
        Expr::CompoundIdentifier(parts) => {
            parts.iter().map(|p| p.value.clone()).collect::<Vec<_>>()
        }
        Expr::Identifier(ident) => vec![ident.value.clone()],
        other => return Err(format!("Unsupported column reference: {other}")),
    };
    let (depth, path) = resolve_column_path(scopes, &segments, database)?;
    let alias = if segments.len() == 1 {
        segments[0].clone()
    } else {
        segments[1..].join(".")
    };
    Ok((alias, depth, path))
}

fn parse_selection_expr(
    expr: &Expr,
    scopes: &[Scope],
    database: &Database,
) -> Result<(String, SelectionElement<PgExtension>), String> {
    match expr {
        Expr::Function(f) if is_json_function(expr) => {
            parse_json_function_expr(f, scopes, database)
        }
        Expr::Value(ast::ValueWithSpan { value, .. }) => match value {
            Value::SingleQuotedString(s) | Value::DoubleQuotedString(s) => {
                Ok((s.clone(), SelectionElement::Constant(s.clone())))
            }
            other => Err(format!("Unsupported literal in SELECT: {other}")),
        },
        _ => {
            let (alias, _, path) = resolve_expr_to_physical_path(expr, scopes, database)?;
            Ok((alias, SelectionElement::Physical(path.leaf_column())))
        }
    }
}

/// Parse `json_object(table.rel.col1, table.rel.col2)` or `json_agg(table.rel.col1, table.rel.col2)`
/// into a SubSelect with Json selection on the related table.
fn parse_json_function_expr(
    func: &ast::Function,
    scopes: &[Scope],
    database: &Database,
) -> Result<(String, SelectionElement<PgExtension>), String> {
    let func_name = func.name.to_string().to_lowercase();
    let cardinality = if func_name == "json_agg" {
        SelectionCardinality::Many
    } else {
        SelectionCardinality::One
    };

    let args: Vec<&Expr> = match &func.args {
        ast::FunctionArguments::List(arg_list) => arg_list
            .args
            .iter()
            .map(|a| match a {
                ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => Ok(e),
                other => Err(format!("Unsupported function argument: {other}")),
            })
            .collect::<Result<_, _>>()?,
        other => return Err(format!("Unsupported function arguments: {other}")),
    };

    if args.is_empty() {
        return Err("json_object/json_agg requires at least one argument".to_string());
    }

    // All arguments must be cross-table column paths through the same relation.
    // For example, both arguments of json_object(c.venue_id.id, c.venue_id.name) follow venue_id.
    let mut relation = None;
    let mut leaf_elements = Vec::new();

    for arg in &args {
        let segments = match arg {
            Expr::CompoundIdentifier(parts) => {
                parts.iter().map(|p| p.value.clone()).collect::<Vec<_>>()
            }
            other => {
                return Err(format!(
                    "json_object/json_agg arguments must be column paths, got: {other}"
                ));
            }
        };

        if segments.len() < 3 {
            return Err(format!(
                "json_object/json_agg arguments must be cross-table paths (table.relation.column), got: {}",
                segments.join(".")
            ));
        }

        let (_, column_path) = resolve_column_path(scopes, &segments, database)?;
        let leaf_col = column_path.leaf_column();
        let leaf_name = segments.last().unwrap().clone();

        // Subselects link the selected row back to its parent.
        let (ColumnPathLink::Relation(link), _) = column_path.split_head() else {
            return Err("Expected a relation in the JSON path".to_string());
        };
        let pairs = link
            .column_pairs
            .iter()
            .map(|pair| pair.flipped())
            .collect::<Vec<_>>();
        let this_relation_id = resolve_relation(&pairs, database)?;

        match &relation {
            None => relation = Some((this_relation_id, leaf_col.table_id, segments[1].clone())),
            Some((id, table_id, _))
                if *id != this_relation_id || *table_id != leaf_col.table_id =>
            {
                return Err(
                    "All json_object/json_agg arguments must reference the same relation"
                        .to_string(),
                );
            }
            _ => {}
        }

        leaf_elements.push(AliasedSelectionElement::new(
            leaf_name,
            SelectionElement::Physical(leaf_col),
        ));
    }

    let (relation_id, table_id, alias) = relation.unwrap();
    let sub_select = AbstractSelect {
        table_id,
        selection: Selection::Json(leaf_elements, cardinality),
        predicate: AbstractPredicate::True,
        order_by: None,
        offset: None,
        limit: None,
    };

    Ok((
        alias,
        SelectionElement::SubSelect(relation_id, Box::new(sub_select)),
    ))
}

fn parse_predicate(
    expr: &Expr,
    scopes: &[Scope],
    params: &[serde_json::Value],
    database: &Database,
) -> Result<AbstractPredicate<PgExtension>, String> {
    match expr {
        Expr::BinaryOp { left, op, right } => match op {
            ast::BinaryOperator::And => {
                let left = parse_predicate(left, scopes, params, database)?;
                let right = parse_predicate(right, scopes, params, database)?;
                Ok(AbstractPredicate::And(Box::new(left), Box::new(right)))
            }
            ast::BinaryOperator::Or => {
                let left = parse_predicate(left, scopes, params, database)?;
                let right = parse_predicate(right, scopes, params, database)?;
                Ok(AbstractPredicate::Or(Box::new(left), Box::new(right)))
            }
            _ => {
                let left_path = parse_column_path_expr(left, scopes, params, database)?;
                let right_path = parse_column_path_expr(right, scopes, params, database)?;

                match op {
                    ast::BinaryOperator::Eq => Ok(AbstractPredicate::Eq(left_path, right_path)),
                    ast::BinaryOperator::NotEq => Ok(AbstractPredicate::Neq(left_path, right_path)),
                    ast::BinaryOperator::Lt => Ok(AbstractPredicate::Lt(left_path, right_path)),
                    ast::BinaryOperator::LtEq => Ok(AbstractPredicate::Lte(left_path, right_path)),
                    ast::BinaryOperator::Gt => Ok(AbstractPredicate::Gt(left_path, right_path)),
                    ast::BinaryOperator::GtEq => Ok(AbstractPredicate::Gte(left_path, right_path)),
                    other => Err(format!("Unsupported operator: {other}")),
                }
            }
        },
        Expr::UnaryOp {
            op: ast::UnaryOperator::Not,
            expr,
        } => {
            let inner = parse_predicate(expr, scopes, params, database)?;
            Ok(AbstractPredicate::Not(Box::new(inner)))
        }
        Expr::Nested(inner) => parse_predicate(inner, scopes, params, database),
        Expr::Exists { subquery, negated } => {
            let some = parse_exists(subquery, scopes, params, database)?;
            Ok(if *negated {
                AbstractPredicate::Not(Box::new(some))
            } else {
                some
            })
        }
        other => Err(format!("Unsupported predicate expression: {other}")),
    }
}

/// Parse `EXISTS (SELECT ... FROM related [AS alias] WHERE <correlation> AND <body>)` as a
/// `Some`. The correlation equates the related row's columns with the enclosing row's columns
/// (`related.venue_id = venues.id`), which identifies the relation; the rest is the body.
fn parse_exists(
    subquery: &ast::Query,
    scopes: &[Scope],
    params: &[serde_json::Value],
    database: &Database,
) -> Result<AbstractPredicate<PgExtension>, String> {
    let select = match subquery.body.as_ref() {
        SetExpr::Select(select) => select,
        other => return Err(format!("Expected SELECT in EXISTS, got: {other}")),
    };

    if !matches!(select.from.as_slice(), [table] if table.joins.is_empty()) {
        return Err("EXISTS needs a FROM with one table".to_string());
    }
    let related = resolve_scope(&select.from, database)?;
    let row_scope = scopes.last().ok_or("EXISTS needs an enclosing row")?;

    let mut conjuncts = vec![];
    if let Some(selection) = &select.selection {
        split_conjuncts(selection, &mut conjuncts);
    }

    // The correlation's column pairs: (the enclosing row's column, the related row's column)
    let column_name = |expr: &Expr, scope_name: &str| -> Option<String> {
        match expr {
            Expr::CompoundIdentifier(parts) if parts.len() == 2 && parts[0].value == scope_name => {
                Some(parts[1].value.clone())
            }
            _ => None,
        }
    };
    let mut correlation = vec![];
    let mut body_conjuncts = vec![];
    for conjunct in conjuncts {
        let pair = match conjunct {
            Expr::BinaryOp {
                left,
                op: ast::BinaryOperator::Eq,
                right,
            } => match (
                column_name(left, &row_scope.name),
                column_name(right, &related.name),
                column_name(left, &related.name),
                column_name(right, &row_scope.name),
            ) {
                (Some(row_column), Some(related_column), _, _)
                | (_, _, Some(related_column), Some(row_column)) => {
                    Some((row_column, related_column))
                }
                _ => None,
            },
            _ => None,
        };
        match pair {
            Some((row, column)) if row_scope.name != related.name => correlation.push((
                RelationColumnPair {
                    self_column_id: resolve_column_id(row_scope.table_id, &row, database)?,
                    foreign_column_id: resolve_column_id(related.table_id, &column, database)?,
                },
                conjunct,
            )),
            _ => body_conjuncts.push(conjunct),
        }
    }

    let equalities = correlation
        .iter()
        .map(|(pair, _)| *pair)
        .collect::<Vec<_>>();
    let relation = resolve_relation(&equalities, database).map_err(|error| {
        format!(
            "EXISTS from '{}' to '{}': {error}",
            row_scope.name, related.name
        )
    })?;
    let keys = relation.column_pairs(database);
    for (pair, conjunct) in correlation {
        if !keys.contains(&pair) {
            body_conjuncts.push(conjunct);
        }
    }

    let mut body_scopes = scopes.to_vec();
    body_scopes.push(related);
    let body = body_conjuncts
        .into_iter()
        .map(|conjunct| parse_predicate(conjunct, &body_scopes, params, database))
        .try_fold(AbstractPredicate::True, |acc, conjunct| {
            conjunct.map(|conjunct| match acc {
                AbstractPredicate::True => conjunct,
                acc => AbstractPredicate::And(Box::new(acc), Box::new(conjunct)),
            })
        })?;

    Ok(AbstractPredicate::Some {
        relation,
        body: Box::new(body),
    })
}

fn split_conjuncts<'a>(expr: &'a Expr, conjuncts: &mut Vec<&'a Expr>) {
    match expr {
        Expr::BinaryOp {
            left,
            op: ast::BinaryOperator::And,
            right,
        } => {
            split_conjuncts(left, conjuncts);
            split_conjuncts(right, conjuncts);
        }
        Expr::Nested(inner) => split_conjuncts(inner, conjuncts),
        other => conjuncts.push(other),
    }
}

fn parse_column_path_expr(
    expr: &Expr,
    scopes: &[Scope],
    params: &[serde_json::Value],
    database: &Database,
) -> Result<ColumnPath<PgExtension>, String> {
    match expr {
        Expr::CompoundIdentifier(_) | Expr::Identifier(_) => {
            let (_, depth, path) = resolve_expr_to_physical_path(expr, scopes, database)?;
            Ok(if depth == 0 {
                ColumnPath::Physical(path)
            } else {
                ColumnPath::Outer { depth, path }
            })
        }
        Expr::Value(ast::ValueWithSpan { value, .. }) => match value {
            Value::Number(n, _) => parse_number_param(n),
            Value::SingleQuotedString(s) | Value::DoubleQuotedString(s) => {
                Ok(ColumnPath::Param(SQLParamContainer::string(s.clone())))
            }
            Value::Boolean(b) => Ok(ColumnPath::Param(SQLParamContainer::bool(*b))),
            Value::Null => Ok(ColumnPath::Null),
            Value::Placeholder(p) => {
                let idx = parse_placeholder_index(p)?;
                if idx == 0 || idx > params.len() {
                    return Err(format!(
                        "Parameter ${idx} out of range (have {} params)",
                        params.len()
                    ));
                }
                let value = &params[idx - 1];
                json_value_to_column_path(value)
            }
            other => Err(format!("Unsupported value: {other}")),
        },
        Expr::UnaryOp {
            op: ast::UnaryOperator::Minus,
            expr,
        } => {
            if let Expr::Value(ast::ValueWithSpan {
                value: Value::Number(n, _),
                ..
            }) = expr.as_ref()
            {
                parse_number_param(&format!("-{n}"))
            } else {
                Err(format!("Unsupported unary expression: -{expr}"))
            }
        }
        other => Err(format!("Unsupported expression in predicate: {other}")),
    }
}

fn parse_number_param(n: &str) -> Result<ColumnPath<PgExtension>, String> {
    if let Ok(i) = n.parse::<i64>() {
        if i >= i32::MIN as i64 && i <= i32::MAX as i64 {
            Ok(ColumnPath::Param(SQLParamContainer::i32(i as i32)))
        } else {
            Ok(ColumnPath::Param(SQLParamContainer::i64(i)))
        }
    } else if let Ok(f) = n.parse::<f64>() {
        Ok(ColumnPath::Param(SQLParamContainer::f64(f)))
    } else {
        Err(format!("Unsupported number: {n}"))
    }
}

fn parse_placeholder_index(placeholder: &str) -> Result<usize, String> {
    if let Some(index_str) = placeholder.strip_prefix('$') {
        index_str
            .parse::<usize>()
            .map_err(|e| format!("Invalid placeholder '{placeholder}': {e}"))
    } else {
        Err(format!("Expected $N placeholder, got: {placeholder}"))
    }
}

fn json_value_to_column_path(value: &serde_json::Value) -> Result<ColumnPath<PgExtension>, String> {
    match value {
        serde_json::Value::String(s) => Ok(ColumnPath::Param(SQLParamContainer::string(s.clone()))),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(ColumnPath::Param(SQLParamContainer::i32(i as i32)))
            } else if let Some(f) = n.as_f64() {
                Ok(ColumnPath::Param(SQLParamContainer::f64(f)))
            } else {
                Err(format!("Unsupported number param: {n}"))
            }
        }
        serde_json::Value::Bool(b) => Ok(ColumnPath::Param(SQLParamContainer::bool(*b))),
        other => Err(format!("Unsupported param value: {other}")),
    }
}

fn parse_order_by(
    order_by_exprs: &[ast::OrderByExpr],
    scopes: &[Scope],
    database: &Database,
) -> Result<exo_sql_pg::AbstractOrderBy<PgExtension>, String> {
    use exo_sql_model::order_by::AbstractOrderByExpr;

    let mut elements = Vec::new();

    for expr in order_by_exprs {
        let (_, _, physical_path) = resolve_expr_to_physical_path(&expr.expr, scopes, database)?;

        let ordering = match &expr.options.sort {
            Some(ast::OrderBySort::Asc) | None => Ordering::Asc,
            Some(ast::OrderBySort::Desc) => Ordering::Desc,
            Some(ast::OrderBySort::Using(_)) => {
                return Err("ORDER BY USING not supported".to_string());
            }
        };

        elements.push((AbstractOrderByExpr::Column(physical_path), ordering));
    }

    Ok(exo_sql_pg::AbstractOrderBy(elements))
}
