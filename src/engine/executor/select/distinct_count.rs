//! Simplify scalar counts only after binding the original query blocks.
use super::*;

/// Shared eligibility for folding COUNT(column) and streaming COUNT(*).
/// A direct column preserves its equality domain across the derived boundary.
/// Expressions can be coerced at that boundary or have observable evaluation.
fn input(outer: &Select) -> Option<&Select> {
    let inner = outer.derived.as_ref()?.as_select()?;
    let source = inner.from.first()?;
    if !inner.distinct
        || outer.selection.is_some()
        || !outer.from.first()?.column_aliases.is_empty()
        || inner.derived.is_some()
        || inner.json_table.is_some()
        || inner.values.is_some()
        || source.sample.is_some()
        || source.system_time.is_some()
        || source.graph_table.is_some()
        || !source.partitions.is_empty()
        || select_references_system_table(inner)
        || inner
            .selection
            .as_ref()
            .is_some_and(derived_inner_selection_unsafe)
        || [inner, outer].into_iter().any(|s| {
            s.from.len() != 1
                || !s.joins.is_empty()
                || s.no_merge
                || s.straight_join
                || s.rls_security_context.is_some()
                || s.rls_expression_settings.is_some()
                || s.limit.is_some()
                || s.offset.is_some()
                || !s.order_by.is_empty()
                || !s.group_by.is_empty()
                || !s.grouping_sets.is_empty()
                || s.group_by_modifier != crate::parser::GroupByModifier::None
                || s.having.is_some()
                || !s.named_windows.is_empty()
                || s.for_update
                || s.lock_clause.is_some()
                || s.sql_calc_found_rows
                || !s.query_hints.is_empty()
                || !s.hint_warnings.is_empty()
        })
        || !inner.projection.iter().all(|item| {
            matches!(
                item,
                SelectItem::Expr {
                    expr: Expr::Identifier(_) | Expr::CompoundIdentifier(_),
                    ..
                }
            )
        })
    {
        return None;
    }
    Some(inner)
}

pub(in crate::engine::executor) fn can_stream_count_star(outer: &Select) -> bool {
    system_count_star_fast_path(outer) && input(outer).is_some()
}

/// COUNT(x) ignores the one possible NULL representative, exactly as
/// COUNT(DISTINCT x) does. A second projected key would change multiplicity.
pub(super) fn flatten(outer: &Select) -> Option<Select> {
    let [SelectItem::Expr {
        expr:
            Expr::Function {
                name,
                args,
                distinct: false,
            },
        alias,
    }] = outer.projection.as_slice()
    else {
        return None;
    };
    if outer.distinct || !name.eq_ignore_ascii_case("count") {
        return None;
    }
    let inner = input(outer)?;
    if matches!(args.as_slice(), [Expr::Wildcard]) && unique_series_projection(inner) {
        let mut flat = inner.clone();
        flat.distinct = false;
        flat.projection = outer.projection.clone();
        return Some(flat);
    }
    let [arg] = args.as_slice() else { return None };
    let [SelectItem::Expr {
        expr,
        alias: source_alias,
    }] = inner.projection.as_slice()
    else {
        return None;
    };
    let table = &outer.from[0];
    let qualifier = table.alias.as_deref().unwrap_or(&table.name);
    let column = match arg {
        Expr::Identifier(n) => n,
        Expr::CompoundIdentifier(parts)
            if parts.len() == 2 && parts[0].eq_ignore_ascii_case(qualifier) =>
        {
            &parts[1]
        }
        _ => return None,
    };
    let source = source_alias.clone().unwrap_or_else(|| expr_name(expr));
    if !column.eq_ignore_ascii_case(&source) {
        return None;
    }
    let mut flat = inner.clone();
    flat.distinct = false;
    flat.projection = vec![SelectItem::Expr {
        expr: Expr::Function {
            name: name.clone(),
            args: vec![expr.clone()],
            distinct: true,
        },
        alias: alias.clone(),
    }];
    Some(flat)
}

/// A single numeric progression has a nonzero step, no NULL rows, and
/// unique values in either direction. Ordinality is unique as well. Never
/// infer uniqueness through a join or an expression on a generated column.
fn unique_series_column(table: &TableRef, expr: &Expr) -> bool {
    let Some(spec) = table.generate_series.as_deref() else {
        return false;
    };
    let column = match expr {
        Expr::Identifier(name) => name,
        Expr::CompoundIdentifier(parts)
            if parts.len() == 2
                && parts[0]
                    .eq_ignore_ascii_case(table.alias.as_deref().unwrap_or("generate_series")) =>
        {
            &parts[1]
        }
        _ => return false,
    };
    let value = spec
        .column_aliases
        .first()
        .map_or("generate_series", String::as_str);
    let ordinal = spec
        .column_aliases
        .get(1)
        .map_or("ordinality", String::as_str);
    (!spec.step.as_ref().is_some_and(planner::expr_is_interval)
        && column.eq_ignore_ascii_case(value))
        || (spec.with_ordinality && column.eq_ignore_ascii_case(ordinal))
}

fn unique_series_projection(select: &Select) -> bool {
    select.projection.iter().all(|item| {
        matches!(item,
        SelectItem::Expr {expr,..} if unique_series_column(&select.from[0],expr))
    })
}

pub(super) fn simplify_series(select: &mut Select) {
    let [table] = select.from.as_slice() else {
        return;
    };
    if table.generate_series.is_none()
        || !select.joins.is_empty()
        || select.derived.is_some()
        || !select.group_by.is_empty()
        || !select.grouping_sets.is_empty()
        || select.group_by_modifier != crate::parser::GroupByModifier::None
        || select.having.is_some()
        || !select.order_by.is_empty()
    {
        return;
    }
    if select.distinct && unique_series_projection(select) {
        select.distinct = false;
    }
    if let [SelectItem::Expr {
        expr: Expr::Function {
            name,
            args,
            distinct,
        },
        ..
    }] = select.projection.as_mut_slice()
    {
        if *distinct
            && name.eq_ignore_ascii_case("count")
            && matches!(args.as_slice(),[arg] if unique_series_column(table,arg))
        {
            *distinct = false;
        }
    }
}
