//! Bound a materialized driver below an unordered chain of LEFT JOINs.
//! Each driver row contributes at least one result, even when a lookup
//! has no match. Keep the outer window because a lookup may fan out.

use super::*;
use crate::parser::{LimitValue, Literal, TableRef};
use crate::storage::{DataTypeKind, ParamTarget as Domain};
use crate::types::Value;

type Columns = HashMap<String, Domain>;
type Scope = HashMap<String, Columns>;

fn ordinary(s: &Select) -> bool {
    s.order_by.is_empty() && ordinary_block(s)
}

pub(super) fn ordinary_block(s: &Select) -> bool {
    s.from.len() == 1
        && s.values.is_none()
        && s.json_table.is_none()
        && !s.no_merge
        && !s.straight_join
        && !s.distinct
        && !s.sql_calc_found_rows
        && s.rls_security_context.is_none()
        && s.rls_expression_settings.is_none()
        && s.lock_clause.is_none()
        && !s.for_update
        && s.named_windows.is_empty()
        && s.query_hints.is_empty()
        && s.hint_warnings.is_empty()
        && s.having.is_none()
        && s.grouping_sets.is_empty()
        && s.group_by_modifier == crate::parser::GroupByModifier::None
        && s.joins
            .iter()
            .all(|j| !j.lateral && !j.straight && !j.natural && j.using_columns.is_empty())
        && s.from
            .iter()
            .chain(s.joins.iter().map(|j| &j.table))
            .all(|t| {
                !t.has_table_function()
                    && t.name != "$nested_join_preserve"
                    && t.system_time.is_none()
                    && t.sample.is_none()
                    && t.column_aliases.is_empty()
                    && t.partitions.is_empty()
                    && t.index_hints.is_empty()
            })
        && !visit::select_body_contains_subquery(s)
}

pub(super) fn field(expr: &Expr) -> Option<(String, String)> {
    let Expr::CompoundIdentifier(parts) = expr else {
        return None;
    };
    let [owner, col] = parts.as_slice() else {
        return None;
    };
    Some((owner.to_ascii_lowercase(), col.to_ascii_lowercase()))
}

fn domain(scope: &Scope, expr: &Expr) -> Option<Domain> {
    if let Expr::Identifier(col) = expr {
        if scope.len() == 1 {
            return scope
                .values()
                .next()?
                .get(&col.to_ascii_lowercase())
                .copied();
        }
    }
    let (owner, col) = field(expr)?;
    scope.get(&owner)?.get(&col).copied()
}

pub(super) fn literal(expr: &Expr) -> Option<Domain> {
    let value = |v: &Value| match v {
        Value::Int(_) | Value::UInt(_) => Some(Domain::Int),
        Value::String(_) | Value::SmallString(_) => Some(Domain::String),
        Value::DateTime(_) => Some(Domain::DateTime),
        Value::Date(_) => Some(Domain::Date),
        _ => None,
    };
    match expr {
        Expr::Literal(Literal::Int(_) | Literal::UInt(_)) => Some(Domain::Int),
        Expr::Literal(Literal::String(_)) => Some(Domain::String),
        Expr::BoundValue(v) => value(v),
        Expr::Placeholder(i) => crate::engine::params::with_current_param(*i, |v| value(v?)),
        Expr::Function {
            name,
            args,
            distinct: false,
        } if name.eq_ignore_ascii_case("STR_TO_DATE") => {
            let [Expr::Literal(Literal::String(s)), Expr::Literal(Literal::String(fmt))] =
                args.as_slice()
            else {
                return None;
            };
            value(&crate::engine::expr::str_to_date_native(s, fmt)?)
        }
        _ => None,
    }
}

// Reject coercions that can turn a skipped row into a lost warning or error.
// CHAR and VARCHAR can share a comparison for filtering, but elimination
// below additionally requires identical domains on both sides of each key.
fn comparison(scope: &Scope, a: &Expr, b: &Expr) -> bool {
    let (Some(x), Some(y)) = (
        domain(scope, a).or_else(|| literal(a)),
        domain(scope, b).or_else(|| literal(b)),
    ) else {
        return false;
    };
    use Domain::*;
    match (x, y) {
        (Int | UInt, Int | UInt)
        | (CollatedString { .. } | CollatedCharString { .. }, String)
        | (String, CollatedString { .. } | CollatedCharString { .. }) => true,
        (
            CollatedString { collation_id: l } | CollatedCharString { collation_id: l },
            CollatedString { collation_id: r } | CollatedCharString { collation_id: r },
        ) => l == r,
        _ => x == y,
    }
}

pub(super) fn safe_filter(scope: &Scope, expr: &Expr) -> bool {
    match expr {
        Expr::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => safe_filter(scope, left) && safe_filter(scope, right),
        Expr::Binary { left, op, right } if crate::parser::boolean::is_comparison!(*op) => {
            comparison(scope, left, right)
        }
        Expr::Function {
            name,
            args,
            distinct: false,
        } if name.eq_ignore_ascii_case("ISNULL") => {
            matches!(args.as_slice(), [arg] if domain(scope, arg).is_some())
        }
        Expr::IsNull(arg) | Expr::IsNotNull(arg) => {
            domain(scope, arg).is_some_and(|d| !matches!(d, Domain::Date | Domain::DateTime))
        }
        _ => false,
    }
}

struct Source {
    columns: Columns,
    keys: Vec<Vec<String>>,
}

// Derive keys from the actual relation, never from NDV or a cost estimate.
fn source(db: &Database, table: &TableRef, derived: Option<&SubQuery>) -> Option<Source> {
    use DataTypeKind as T;
    let body = match derived {
        None => None,
        Some(SubQuery::Select(s))
            if ordinary(s)
                && s.derived.is_none()
                && s.joins.is_empty()
                && s.limit.is_none()
                && s.offset.is_none() =>
        {
            Some(s.as_ref())
        }
        _ => return None,
    };
    let base = body.map_or(table, |s| &s.from[0]);
    if crate::engine::executor::cte::lookup_cte(&base.name).is_some() {
        return None;
    }
    let schema = db.table(&base.name).ok()?;
    if schema.system || schema.row_security.enabled || schema.partitioning.is_some() {
        return None;
    }
    let mut columns = Columns::new();
    for (_, c) in schema.iter_select_columns() {
        if c.generated_expr.is_some() && !c.generated_stored {
            return None;
        }
        if c.data_type.is_integer()
            || matches!(
                c.data_type,
                T::Char { .. } | T::VarChar { .. } | T::Text { .. } | T::Date | T::DateTime { .. }
            )
        {
            columns.insert(
                c.name.to_ascii_lowercase(),
                Domain::for_column_with_collation(
                    &c.data_type,
                    c.unsigned,
                    c.collation.as_deref().or(Some(&schema.collation)),
                ),
            );
        }
    }
    if let Some(s) = body {
        if let Some(filter) = &s.selection {
            let local = Scope::from([(base.optimizer_hint_name().to_ascii_lowercase(), columns)]);
            if !safe_filter(&local, filter) {
                return None;
            }
            columns = local.into_values().next()?;
        }
        if s.group_by.is_empty() {
            if !matches!(
                s.projection.as_slice(),
                [SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)]
            ) {
                return None;
            }
            return Some(Source {
                columns,
                keys: vec![],
            });
        }
        // A derived read performs its own primary-definition check. Do not
        // elide that read on a table with a replacement primary definition.
        if schema.primary_definition_scn != 0 {
            return None;
        }
        return grouped_source(s, base, &columns);
    }
    let keys = schema
        .iter_queryable_indexes()
        .filter(|i| {
            i.unique
                && i.predicate.is_none()
                && !i.has_prefix_columns()
                && !i.has_expression_parts()
                && !i.has_multi_valued_parts()
        })
        .map(|i| i.columns.iter().map(|c| c.to_ascii_lowercase()).collect())
        .collect();
    Some(Source { columns, keys })
}

fn grouped_source(s: &Select, base: &TableRef, columns: &Columns) -> Option<Source> {
    // A bare grouping identifier may name an output alias. Only
    // accept actual base columns from the local source.
    let local_column = |expr: &Expr| {
        if !matches!(expr, Expr::Identifier(_))
            && !field(expr)
                .is_some_and(|(owner, _)| owner.eq_ignore_ascii_case(base.optimizer_hint_name()))
        {
            return None;
        }
        let col = direct_column_name(expr)?;
        columns.contains_key(&col).then_some(col)
    };
    let mut group = s
        .group_by
        .iter()
        .map(local_column)
        .collect::<Option<HashSet<_>>>()?;
    let mut outputs = Columns::new();
    let mut key = Vec::new();
    for item in &s.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return None;
        };
        let name = output_name(item)?;
        let col = match expr {
            Expr::Function {
                name,
                args,
                distinct: false,
            } if name.eq_ignore_ascii_case("MAX") || name.eq_ignore_ascii_case("MIN") => {
                let [arg] = args.as_slice() else { return None };
                local_column(arg)?
            }
            _ => {
                let c = local_column(expr)?;
                if !group.remove(&c) {
                    return None;
                }
                key.push(name.clone());
                c
            }
        };
        if outputs.insert(name, *columns.get(&col)?).is_some() {
            return None;
        }
    }
    if !group.is_empty() || key.is_empty() {
        return None;
    }
    Some(Source {
        columns: outputs,
        keys: vec![key],
    })
}

fn covered(scope: &Scope, alias: &str, keys: &[Vec<String>], condition: &Expr) -> bool {
    if keys.is_empty() {
        return false;
    }
    let mut terms = vec![];
    crate::parser::boolean::collect_expr_conjuncts(condition, &mut terms);
    let mut matched = HashSet::new();
    for term in terms {
        let Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } = term
        else {
            return false;
        };
        let (Some((l, lc)), Some((r, rc))) = (field(left), field(right)) else {
            return false;
        };
        if (l == alias) == (r == alias) || domain(scope, left) != domain(scope, right) {
            return false;
        }
        matched.insert(if l == alias { lc } else { rc });
    }
    keys.iter()
        .any(|k| !k.is_empty() && k.iter().all(|c| matched.contains(c)))
}

pub(super) fn mark(required: &mut Required, expr: &Expr) {
    use visit::AstVisitor;
    visit::inspect_value_expr(
        expr,
        |node| {
            required.enter_expr(node);
            true
        },
        |_| {},
    );
}

fn page_driver(db: &Database, outer: &Select) -> Option<(Select, Vec<bool>)> {
    let inner = outer.derived.as_ref()?.as_select()?;
    if !ordinary(outer)
        || !ordinary(inner)
        || !outer.group_by.is_empty()
        || !inner.group_by.is_empty()
        || inner.limit.is_some()
        || inner.offset.is_some()
        || !outer.joins.iter().all(|j| j.join_type == JoinType::Left)
        || !inner
            .joins
            .iter()
            .all(|j| matches!(j.join_type, JoinType::Inner | JoinType::Cross))
        || planner::select_has_aggregate(db, outer)
        || planner::select_has_aggregate(db, inner)
    {
        return None;
    }
    let alias = outer.from[0].optimizer_hint_name().to_ascii_lowercase();
    let mut required = Required::default();
    for item in &outer.projection {
        match item {
            SelectItem::Expr { expr, .. } if repeatable_aggregate_filter(expr) => {
                mark(&mut required, expr)
            }
            SelectItem::QualifiedWildcard(q) => {
                required.all.insert(q.to_ascii_lowercase());
            }
            _ => return None,
        }
    }
    let mut scope = Scope::new();
    let base = &inner.from[0];
    scope.insert(
        base.optimizer_hint_name().to_ascii_lowercase(),
        source(db, base, inner.derived.as_ref())?.columns,
    );
    for join in &inner.joins {
        let input = source(db, &join.table, join.derived.as_ref())?;
        let name = join.table.optimizer_hint_name().to_ascii_lowercase();
        if scope.insert(name, input.columns).is_some() {
            return None;
        }
        if join
            .condition
            .as_ref()
            .is_some_and(|on| !safe_filter(&scope, on))
        {
            return None;
        }
    }
    if inner
        .selection
        .as_ref()
        .is_some_and(|expr| !safe_filter(&scope, expr))
    {
        return None;
    }
    let mut inner = inner.clone();
    planner::freeze_select_wildcards(db, &mut inner).ok()?;
    let map = build_alias_map(&inner)?;
    if map.len() != inner.projection.len() {
        return None;
    }
    let outputs = map
        .iter()
        .filter_map(|(name, expr)| Some((name.clone(), domain(&scope, expr)?)))
        .collect();
    let mut outer_scope = Scope::from([(alias.clone(), outputs)]);
    if let Some(filter) = &outer.selection {
        if visit::any_expr(filter, |node| matches!(node, Expr::Identifier(_)))
            || !safe_filter(&outer_scope, filter)
        {
            return None;
        }
        let moved = rewrite_for_pushdown(filter, &alias, &map)?;
        inner.selection =
            combine_conjuncts(inner.selection.take().into_iter().chain([moved]).collect());
    }
    let mut removable = Vec::with_capacity(outer.joins.len());
    for join in &outer.joins {
        let name = join.table.optimizer_hint_name().to_ascii_lowercase();
        let input = source(db, &join.table, join.derived.as_ref())?;
        if outer_scope.insert(name.clone(), input.columns).is_some() {
            return None;
        }
        let on = join.condition.as_ref()?;
        if !safe_filter(&outer_scope, on) {
            return None;
        }
        removable.push(covered(&outer_scope, &name, &input.keys, on));
    }
    // Walk backwards so later ON clauses keep their dependencies. Only
    // ordinary '=' over a complete, compatible key proves at most one match.
    for (join, remove) in outer.joins.iter().zip(&mut removable).rev() {
        let name = join.table.optimizer_hint_name().to_ascii_lowercase();
        *remove &= required.bare.is_empty()
            && !required.all.contains(&name)
            && !required.qualified.contains_key(&name);
        if !*remove {
            mark(&mut required, join.condition.as_ref()?);
        }
    }
    if !required.all.contains(&alias) {
        reduce_projection(&mut inner.projection, &alias, &required);
    }
    // Rebind the moved filter before changing anything in the caller.
    planner::validate_select_column_references(db, &inner).ok()?;
    Some((inner, removable))
}

pub(crate) fn bound_left_join_driver(db: &Database, select: &mut Select) {
    if select.limit.is_none()
        || select.joins.is_empty()
        || select.derived.is_none()
        || !planner::decorrelate_enabled_external()
    {
        return;
    }
    let Some(limit) = planner::limit_usize(select.limit.as_ref()) else {
        return;
    };
    let offset = match &select.offset {
        None => 0,
        Some(v) => match planner::limit_usize(Some(v)) {
            Some(n) => n,
            None => return,
        },
    };
    let Some(rows) = limit.checked_add(offset) else {
        return;
    };
    if limit == 0 || rows > crate::engine::executor::vec::batch::DEFAULT_BATCH_ROWS {
        return;
    }
    let Some((mut inner, removable)) = page_driver(db, select) else {
        return;
    };
    inner.limit = Some(LimitValue::Rows(rows));
    let mut mask = removable.into_iter();
    select.joins.retain(|_| mask.next() == Some(false));
    select.selection = None;
    select.derived = Some(SubQuery::Select(Box::new(inner)));
}
