// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Output-column lineage for PII redaction.
//!
//! Name-only matching misses `email AS contact`, `lower(email)`, and
//! whole-row constructors (`row_to_json(u)`). This walk taints an output
//! expression when any input it reads is a configured PII column or a
//! sensitive column name, and rejects whole-row constructs that would
//! embed those columns inside one opaque value.

use std::collections::{HashMap, HashSet};

use pg_query::protobuf::node::Node as NodeEnum;
use pg_query::protobuf::{
    AExprKind, Alias, CaseExpr, CaseWhen, ColumnRef, CommonTableExpr, FuncCall, JsonExprOp,
    MinMaxOp, Node, RangeFunction, RangeSubselect, RangeVar, ResTarget, ReturningClause, RowExpr,
    SelectStmt, SubLink, SubLinkType, XmlExprOp,
};

use crate::error::PolicyError;
use crate::filter::{PolicyFilter, configured_pii_names, is_pii_column, is_unmasked_column};
use crate::parse::parse_statement;

/// A column the caller already knows (from config, a prior catalog lookup,
/// or `RowDescription` metadata).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogColumn {
    pub schema: String,
    pub table: String,
    pub column: String,
}

/// A view or materialized view expanded before column lineage, so
/// `SELECT email FROM user_emails` still sees `users.email`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewBody {
    /// `pg_get_viewdef` text (a SELECT).
    pub sql: String,
    /// View column names in `attnum` order. Applied when the analyzed target
    /// list has the same length.
    pub columns: Vec<String>,
}

/// A base relation whose column list was not available, so a whole-row or
/// star reference could not be classified. Callers load `pg_attribute` and
/// re-analyze; if it is still unresolved the query fails closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedRelation {
    pub schema: String,
    pub name: String,
}

/// What to redact or refuse in a statement's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLineage {
    /// Result column names (aliases included) whose cells must be redacted.
    pub redact_names: Vec<String>,
    /// Whole-row constructs that cannot be redacted safely.
    pub rejections: Vec<String>,
    /// Relations that need a catalog column list before a decision is safe.
    pub unresolved_whole_rows: Vec<UnresolvedRelation>,
    /// Unqualified relation names (lowercased as parsed) that were not in
    /// `schema_of`. Callers resolve them through the session `search_path`
    /// and re-analyze; until then they are assumed to live in `public`.
    pub unqualified_relations: Vec<String>,
}

impl OutputLineage {
    pub fn is_clean(&self) -> bool {
        self.redact_names.is_empty()
            && self.rejections.is_empty()
            && self.unresolved_whole_rows.is_empty()
    }
}

/// Analyze `sql`. `known_columns` may be empty; configured PII still taints
/// matching references, and star / whole-row reads of an unknown table are
/// reported in [`OutputLineage::unresolved_whole_rows`] when sensitive-name
/// heuristics are on. Unqualified relations are assumed to be in `public`;
/// use [`analyze_output_lineage_resolved`] once their schemas are known.
pub fn analyze_output_lineage(
    sql: &str,
    filter: &PolicyFilter,
    known_columns: &[CatalogColumn],
) -> Result<OutputLineage, PolicyError> {
    analyze_output_lineage_resolved(sql, filter, known_columns, &HashMap::new())
}

/// Like [`analyze_output_lineage`], with `schema_of` mapping an unqualified
/// relation name to the schema the session `search_path` resolves it to.
pub fn analyze_output_lineage_resolved(
    sql: &str,
    filter: &PolicyFilter,
    known_columns: &[CatalogColumn],
    schema_of: &HashMap<String, String>,
) -> Result<OutputLineage, PolicyError> {
    analyze_output_lineage_with_views(sql, filter, known_columns, schema_of, &HashMap::new())
}

/// Like [`analyze_output_lineage_resolved`], expanding `views` (keyed
/// `schema.name`, lowercased) so PII inside a view or matview is not laundered.
pub fn analyze_output_lineage_with_views(
    sql: &str,
    filter: &PolicyFilter,
    known_columns: &[CatalogColumn],
    schema_of: &HashMap<String, String>,
    views: &HashMap<String, ViewBody>,
) -> Result<OutputLineage, PolicyError> {
    analyze_output_lineage_with_unmask(sql, filter, &[], known_columns, schema_of, views)
        .map(|out| out.lineage)
}

/// [`OutputLineage`] plus the output names that [`analyze_output_lineage_with_unmask`]
/// found to come straight from an `unmask_columns` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmaskedLineage {
    pub lineage: OutputLineage,
    /// Result column names (aliases included) whose value is a direct
    /// reference to an unmasked column, through aliases, subqueries, CTEs
    /// and views. Callers that also mask by output *name* (personal-data
    /// heuristics) should not mask these. Never contains a name in
    /// `lineage.redact_names`.
    pub unmasked_names: Vec<String>,
}

/// Like [`analyze_output_lineage_with_views`], with `unmask` listing
/// `schema.table.column` entries exempt from the personal-data name
/// heuristics (matched like `pii_columns`). An entry never exempts a
/// configured `pii_columns` column or a secret-looking name
/// (`password*`, `*_hash`, `*token*`, `secret`, `ssn`). With an empty
/// `unmask` the result is the same as [`analyze_output_lineage_with_views`].
pub fn analyze_output_lineage_with_unmask(
    sql: &str,
    filter: &PolicyFilter,
    unmask: &[String],
    known_columns: &[CatalogColumn],
    schema_of: &HashMap<String, String>,
    views: &HashMap<String, ViewBody>,
) -> Result<UnmaskedLineage, PolicyError> {
    let row_functions = HashSet::new();
    analyze_output_lineage_with_catalog(
        sql,
        filter,
        &LineageCatalog {
            unmask,
            known_columns,
            schema_of,
            views,
            row_functions: &row_functions,
        },
    )
}

/// What the caller read from the database catalog for
/// [`analyze_output_lineage_with_catalog`].
#[derive(Clone, Copy)]
pub struct LineageCatalog<'a> {
    /// `unmask_columns` entries of the profile.
    pub unmask: &'a [String],
    pub known_columns: &'a [CatalogColumn],
    /// Schema an unqualified relation name resolves to.
    pub schema_of: &'a HashMap<String, String>,
    pub views: &'a HashMap<String, ViewBody>,
    /// Names of functions that take a row as their only argument. PostgreSQL
    /// reads `x.name` as `name(x)` when `x` has no column `name`, so such a
    /// reference stands for the whole row.
    pub row_functions: &'a HashSet<String>,
}

/// Like [`analyze_output_lineage_with_unmask`], with everything known about
/// the database in one place.
pub fn analyze_output_lineage_with_catalog(
    sql: &str,
    filter: &PolicyFilter,
    catalog: &LineageCatalog<'_>,
) -> Result<UnmaskedLineage, PolicyError> {
    let LineageCatalog {
        unmask,
        known_columns,
        schema_of,
        views,
        row_functions,
    } = *catalog;
    let parsed = parse_statement(sql.trim())?;
    let mut analysis = Analysis {
        filter,
        unmask,
        unmasked_out: Vec::new(),
        known: known_columns,
        schema_of,
        views,
        row_functions,
        view_stack: Vec::new(),
        ctes: HashMap::new(),
        redact: Vec::new(),
        rejections: Vec::new(),
        unresolved: Vec::new(),
        unqualified: Vec::new(),
    };
    for stmt in &parsed.protobuf.stmts {
        let Some(root) = stmt.stmt.as_ref().and_then(|n| n.node.as_ref()) else {
            continue;
        };
        match root {
            NodeEnum::SelectStmt(sel) => {
                analysis.analyze_select(sel, &[], true);
            }
            NodeEnum::ExplainStmt(explain) => {
                // EXPLAIN returns a plan, not the query's columns, so there is
                // nothing to redact by name; whole-row rejections still apply.
                if let Some(NodeEnum::SelectStmt(sel)) =
                    explain.query.as_ref().and_then(|n| n.node.as_ref())
                {
                    analysis.analyze_select(sel, &[], false);
                }
            }
            NodeEnum::InsertStmt(stmt) => analysis.analyze_returning(
                stmt.with_clause.as_ref(),
                stmt.relation.as_ref(),
                &[],
                stmt.returning_clause.as_ref(),
            ),
            NodeEnum::UpdateStmt(stmt) => analysis.analyze_returning(
                stmt.with_clause.as_ref(),
                stmt.relation.as_ref(),
                &stmt.from_clause,
                stmt.returning_clause.as_ref(),
            ),
            NodeEnum::DeleteStmt(stmt) => analysis.analyze_returning(
                stmt.with_clause.as_ref(),
                stmt.relation.as_ref(),
                &stmt.using_clause,
                stmt.returning_clause.as_ref(),
            ),
            NodeEnum::MergeStmt(stmt) => analysis.analyze_returning(
                stmt.with_clause.as_ref(),
                stmt.relation.as_ref(),
                stmt.source_relation
                    .as_deref()
                    .map(std::slice::from_ref)
                    .unwrap_or_default(),
                stmt.returning_clause.as_ref(),
            ),
            _ => {}
        }
    }
    analysis.redact.sort();
    analysis.redact.dedup();
    let mut unmasked_names = analysis.unmasked_out;
    unmasked_names.retain(|name| !analysis.redact.iter().any(|r| r.eq_ignore_ascii_case(name)));
    unmasked_names.sort();
    unmasked_names.dedup();
    Ok(UnmaskedLineage {
        lineage: OutputLineage {
            redact_names: analysis.redact,
            rejections: analysis.rejections,
            unresolved_whole_rows: analysis.unresolved,
            unqualified_relations: analysis.unqualified,
        },
        unmasked_names,
    })
}

#[derive(Clone)]
struct DerivedCol {
    name: String,
    tainted: bool,
    /// The value is a direct reference to an `unmask_columns` entry, so the
    /// personal-data name heuristic does not apply to this column's name.
    /// Only ever set when `unmask` is non-empty.
    unmasked: bool,
}

#[derive(Clone)]
enum RelKind {
    Table,
    Derived(Vec<DerivedCol>),
    /// A FROM item whose column list we do not model: set-returning
    /// functions (`jsonb_each_text(to_jsonb(u))`), `XMLTABLE`, `JSON_TABLE`.
    /// `tainted` means its inputs read sensitive data, so every column it
    /// produces is treated as sensitive.
    Opaque {
        tainted: bool,
    },
}

#[derive(Clone)]
struct Rel {
    schema: String,
    name: String,
    alias: String,
    kind: RelKind,
}

enum ExprKind {
    Value,
    Tainted,
    Star(Vec<usize>),
    WholeRow(usize),
}

enum Sensitivity {
    Clean,
    Names(Vec<String>),
    /// `also` are configured PII names we can already redact; the rest of
    /// the column list is unknown and heuristics may still apply.
    Unresolved {
        also: Vec<String>,
    },
}

struct Analysis<'a> {
    filter: &'a PolicyFilter,
    unmask: &'a [String],
    /// Exported output names that are direct references to unmasked columns.
    unmasked_out: Vec<String>,
    known: &'a [CatalogColumn],
    schema_of: &'a HashMap<String, String>,
    views: &'a HashMap<String, ViewBody>,
    row_functions: &'a HashSet<String>,
    view_stack: Vec<String>,
    ctes: HashMap<String, Vec<DerivedCol>>,
    redact: Vec<String>,
    rejections: Vec<String>,
    unresolved: Vec<UnresolvedRelation>,
    unqualified: Vec<String>,
}

/// Label used in rejections for an opaque FROM item fed by sensitive data.
const OPAQUE_SENSITIVE_COLUMNS: &str = "all columns (computed from sensitive input)";

/// Built-in functions that `x.name` can call with the whole row of `x`.
const BUILTIN_ROW_FUNCTIONS: &[&str] = &[
    "any_value",
    "array_agg",
    "concat",
    "json_agg",
    "json_agg_strict",
    "json_build_array",
    "jsonb_agg",
    "jsonb_agg_strict",
    "jsonb_build_array",
    "quote_literal",
    "quote_nullable",
    "record_out",
    "record_send",
    "row_to_json",
    "to_json",
    "to_jsonb",
];

const WHOLE_ROW_FUNCS: &[&str] = &[
    "row_to_json",
    "to_json",
    "to_jsonb",
    "json_agg",
    "jsonb_agg",
    "array_agg",
];

impl Analysis<'_> {
    fn analyze_select(&mut self, sel: &SelectStmt, outer: &[Rel], export: bool) -> Vec<DerivedCol> {
        let saved = self.ctes.clone();
        if let Some(with) = &sel.with_clause {
            for cte in &with.ctes {
                self.define_cte(cte, with.recursive);
            }
        }
        let cols = if is_set_operation(sel.op) {
            let left = sel
                .larg
                .as_ref()
                .map(|s| self.analyze_select(s, outer, false))
                .unwrap_or_default();
            let right = sel
                .rarg
                .as_ref()
                .map(|s| self.analyze_select(s, outer, false))
                .unwrap_or_default();
            merge_union(left, right)
        } else if !sel.values_lists.is_empty() {
            self.analyze_values(&sel.values_lists, outer)
        } else {
            let mut scope = outer.to_vec();
            self.bind_from(&sel.from_clause, &mut scope);
            let mut cols = Vec::new();
            for target in &sel.target_list {
                let Some(NodeEnum::ResTarget(rt)) = target.node.as_ref() else {
                    continue;
                };
                cols.extend(self.analyze_target(rt, &scope, export));
            }
            cols
        };
        // Plain targets were exported by `analyze_target`.
        if export && (is_set_operation(sel.op) || !sel.values_lists.is_empty()) {
            for col in &cols {
                if col.tainted {
                    self.push_redact(&col.name);
                } else if col.unmasked {
                    self.unmasked_out.push(col.name.clone());
                }
            }
        }
        self.ctes = saved;
        cols
    }

    /// Columns of a `VALUES` list, named `column1`, `column2`, … as PostgreSQL
    /// does. A column is as sensitive as its most sensitive row.
    fn analyze_values(&mut self, rows: &[Node], outer: &[Rel]) -> Vec<DerivedCol> {
        let mut merged: Option<Vec<DerivedCol>> = None;
        for row in rows {
            let Some(NodeEnum::List(row)) = row.node.as_ref() else {
                continue;
            };
            let mut cols = Vec::new();
            for item in &row.items {
                let target = ResTarget {
                    val: Some(Box::new(item.clone())),
                    ..Default::default()
                };
                cols.extend(self.analyze_target(&target, outer, false));
            }
            for (idx, col) in cols.iter_mut().enumerate() {
                col.name = format!("column{}", idx + 1);
            }
            merged = Some(match merged {
                Some(seen) => merge_union(seen, cols),
                None => cols,
            });
        }
        merged.unwrap_or_default()
    }

    /// `INSERT`/`UPDATE`/`DELETE … RETURNING` output columns. The target
    /// relation is in scope, plus `UPDATE FROM` / `DELETE USING`.
    fn analyze_returning(
        &mut self,
        with: Option<&pg_query::protobuf::WithClause>,
        relation: Option<&RangeVar>,
        extra_from: &[Node],
        returning: Option<&ReturningClause>,
    ) {
        let Some(returning) = returning else {
            return;
        };
        let saved = self.ctes.clone();
        if let Some(with) = with {
            for cte in &with.ctes {
                self.define_cte(cte, with.recursive);
            }
        }
        let mut scope = Vec::new();
        if let Some(rv) = relation {
            scope.push(self.target_rel(rv));
        }
        self.bind_from(extra_from, &mut scope);
        // `old` and `new` are the target's row before and after the change.
        // `RETURNING WITH (OLD AS o)` renames them. They come last: a table
        // in `FROM` with the same name wins.
        if let Some(rv) = relation {
            let renamed = returning
                .options
                .iter()
                .filter_map(|n| match n.node.as_ref() {
                    Some(NodeEnum::ReturningOption(option)) => Some(option.value.as_str()),
                    _ => None,
                });
            for alias in ["old", "new"].into_iter().chain(renamed) {
                let mut rel = self.target_rel(rv);
                rel.alias = alias.to_owned();
                scope.push(rel);
            }
        }
        for target in &returning.exprs {
            let Some(NodeEnum::ResTarget(rt)) = target.node.as_ref() else {
                continue;
            };
            self.analyze_target(rt, &scope, true);
        }
        self.ctes = saved;
    }

    fn define_cte(&mut self, node: &Node, recursive: bool) {
        let Some(NodeEnum::CommonTableExpr(cte)) = node.node.as_ref() else {
            return;
        };
        let Some(query) = cte.ctequery.as_ref() else {
            return;
        };
        let Some(NodeEnum::SelectStmt(sel)) = query.node.as_ref() else {
            return;
        };
        let key = cte.ctename.to_ascii_lowercase();
        // Provisional entry so a recursive arm resolves as a CTE, not a table.
        self.ctes.insert(key.clone(), Vec::new());
        let mut cols = apply_cte_aliases(cte, self.analyze_select(sel, &[], false));
        if recursive {
            // Second pass so taint from the first pass flows through the
            // self-reference. Only WITH RECURSIVE pays for it; analyzing every
            // CTE twice doubled the cost at each nesting level.
            self.ctes.insert(key.clone(), cols);
            cols = apply_cte_aliases(cte, self.analyze_select(sel, &[], false));
        }
        self.ctes.insert(key, cols);
    }

    fn bind_from(&mut self, nodes: &[Node], scope: &mut Vec<Rel>) {
        for node in nodes {
            self.bind_from_node(node, scope);
        }
    }

    fn bind_from_node(&mut self, node: &Node, scope: &mut Vec<Rel>) {
        let Some(inner) = node.node.as_ref() else {
            return;
        };
        match inner {
            NodeEnum::RangeVar(rv) => {
                let rel = self.rel_from_range(rv);
                scope.push(match &rv.alias {
                    Some(alias) if !alias.colnames.is_empty() => {
                        self.rename_columns(rel, &alias.colnames)
                    }
                    _ => rel,
                });
            }
            NodeEnum::JoinExpr(join) => {
                let first = scope.len();
                if let Some(larg) = &join.larg {
                    self.bind_from_node(larg, scope);
                }
                if let Some(rarg) = &join.rarg {
                    self.bind_from_node(rarg, scope);
                }
                if let Some(alias) = &join.alias {
                    let merged = join.is_natural || !join.using_clause.is_empty();
                    let sides = scope.split_off(first);
                    scope.push(self.aliased_join(&sides, alias, merged));
                }
            }
            NodeEnum::RangeSubselect(sub) => self.bind_subselect(sub, scope),
            NodeEnum::RangeTableSample(sample) => {
                if let Some(relation) = &sample.relation {
                    self.bind_from_node(relation, scope);
                }
            }
            NodeEnum::RangeFunction(func) => self.bind_function(func, scope),
            // XMLTABLE, JSON_TABLE, …: columns are not modelled, so fail
            // closed and treat everything they produce as sensitive.
            _ => scope.push(Rel {
                schema: String::new(),
                name: String::new(),
                alias: String::new(),
                kind: RelKind::Opaque { tainted: true },
            }),
        }
    }

    /// Functions in FROM may read earlier FROM items without `LATERAL`, so
    /// they are evaluated against the scope bound so far. A whole-row
    /// argument such as `to_jsonb(u)` is rejected by the usual whole-row
    /// rules; any other sensitive input taints every output column.
    /// `FROM pg_stat_get_activity(…)`: only the column with the SQL text is
    /// sensitive. An alias can rename columns, so it is found by position.
    fn query_text_columns(&self, func: &RangeFunction) -> Option<Rel> {
        let [item] = func.functions.as_slice() else {
            return None;
        };
        let call = match item.node.as_ref() {
            Some(NodeEnum::List(list)) => list.items.first()?,
            _ => item,
        };
        let Some(NodeEnum::FuncCall(call)) = call.node.as_ref() else {
            return None;
        };
        let function = func_name(call)?;
        if func.is_rowsfrom
            || func.ordinality
            || function == "pg_stat_get_backend_activity"
            || !self.returns_query_text(&function)
        {
            return None;
        }
        let renamed: Vec<&str> = func
            .alias
            .iter()
            .flat_map(|alias| alias.colnames.iter().filter_map(node_str))
            .collect();
        let is_text = |(i, name): (usize, &&str)| match function.as_str() {
            "pg_stat_get_activity" => i == 5,
            // Older versions have one column less before it.
            "pg_stat_statements" => i == 4 || (i == 3 && *name != "queryid"),
            _ => false,
        };
        let mut cols: Vec<DerivedCol> = renamed
            .iter()
            .enumerate()
            .map(|(i, name)| DerivedCol {
                name: (*name).to_owned(),
                tainted: is_text((i, name)),
                unmasked: false,
            })
            .collect();
        if !cols.iter().any(|c| c.tainted) {
            cols.push(DerivedCol {
                name: "query".into(),
                tainted: true,
                unmasked: false,
            });
        }
        let alias = func
            .alias
            .as_ref()
            .map(|a| a.aliasname.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| function.clone());
        Some(Rel {
            schema: String::new(),
            name: alias.clone(),
            alias,
            kind: RelKind::Derived(cols),
        })
    }

    /// Functions that return SQL other sessions ran, values included.
    fn returns_query_text(&self, function: &str) -> bool {
        self.filter.hides_diagnostic_values()
            && matches!(
                function,
                "pg_stat_get_activity" | "pg_stat_get_backend_activity" | "pg_stat_statements"
            )
    }

    fn bind_function(&mut self, func: &RangeFunction, scope: &mut Vec<Rel>) {
        if let Some(rel) = self.query_text_columns(func) {
            scope.push(rel);
            return;
        }
        let mut tainted = false;
        let mut first_name = None;
        for item in &func.functions {
            let call = match item.node.as_ref() {
                Some(NodeEnum::List(list)) => list.items.first(),
                Some(_) => Some(item),
                None => None,
            };
            let Some(call) = call else {
                continue;
            };
            if first_name.is_none()
                && let Some(NodeEnum::FuncCall(f)) = call.node.as_ref()
            {
                first_name = func_name(f);
            }
            let kind = self.eval_expr(call, scope);
            if self.kind_taints(kind, scope) {
                tainted = true;
            }
        }
        let alias = func
            .alias
            .as_ref()
            .map(|a| a.aliasname.clone())
            .filter(|s| !s.is_empty())
            .or(first_name)
            .unwrap_or_default();
        scope.push(Rel {
            schema: String::new(),
            name: alias.clone(),
            alias,
            kind: RelKind::Opaque { tainted },
        });
    }

    fn bind_subselect(&mut self, sub: &RangeSubselect, scope: &mut Vec<Rel>) {
        let outer: Vec<Rel> = if sub.lateral {
            scope.clone()
        } else {
            Vec::new()
        };
        let Some(query) = sub.subquery.as_ref() else {
            return;
        };
        let Some(NodeEnum::SelectStmt(sel)) = query.node.as_ref() else {
            return;
        };
        let mut cols = self.analyze_select(sel, &outer, false);
        if let Some(alias) = &sub.alias {
            apply_alias_colnames(&alias.colnames, &mut cols);
        }
        let alias = sub
            .alias
            .as_ref()
            .map(|a| a.aliasname.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "subquery".to_owned());
        scope.push(Rel {
            schema: String::new(),
            name: alias.clone(),
            alias,
            kind: RelKind::Derived(cols),
        });
    }

    /// `table AS t(a, b, …)`: the columns under their new names.
    fn rename_columns(&mut self, rel: Rel, names: &[Node]) -> Rel {
        if matches!(rel.kind, RelKind::Opaque { .. }) {
            return rel;
        }
        let kind = if self.has_column_list(&rel) {
            let mut cols = self.star_cols(&rel);
            apply_alias_colnames(names, &mut cols);
            RelKind::Derived(cols)
        } else {
            // Names cannot be matched to columns until the caller loads them.
            self.push_unresolved(&rel);
            RelKind::Opaque { tainted: true }
        };
        Rel { kind, ..rel }
    }

    /// `(a JOIN b …) AS j(…)`: `j` hides `a` and `b` and has the columns of
    /// both. `merged` is a join that shows some columns once.
    fn aliased_join(&mut self, sides: &[Rel], alias: &Alias, merged: bool) -> Rel {
        let mut tainted = false;
        let mut complete = true;
        let mut cols = Vec::new();
        for rel in sides {
            match rel.kind {
                RelKind::Opaque { tainted: side } => {
                    tainted |= side;
                    complete = false;
                }
                _ if self.has_column_list(rel) => cols.extend(self.star_cols(rel)),
                _ => {
                    self.push_unresolved(rel);
                    tainted = true;
                    complete = false;
                }
            }
        }
        // A merged column comes from both sides.
        let sensitive: Vec<String> = cols
            .iter()
            .filter(|c| self.derived_is_sensitive(c))
            .map(|c| c.name.to_ascii_lowercase())
            .collect();
        for col in &mut cols {
            col.tainted |= sensitive.contains(&col.name.to_ascii_lowercase());
        }
        let kind = if complete && (alias.colnames.is_empty() || !merged) {
            apply_alias_colnames(&alias.colnames, &mut cols);
            RelKind::Derived(cols)
        } else {
            RelKind::Opaque {
                tainted: tainted || !sensitive.is_empty(),
            }
        };
        Rel {
            schema: String::new(),
            name: alias.aliasname.clone(),
            alias: alias.aliasname.clone(),
            kind,
        }
    }

    /// False when the columns of `rel` matter and are not known. With nothing
    /// configured to mask, they do not matter.
    fn has_column_list(&self, rel: &Rel) -> bool {
        !matches!(rel.kind, RelKind::Table)
            || self.known_columns(rel).is_some()
            || (self.filter.pii_columns.is_empty() && !self.filter.name_heuristics_enabled())
    }

    /// The table a command changes. PostgreSQL does not look for it among the
    /// `WITH` queries.
    fn target_rel(&mut self, rv: &RangeVar) -> Rel {
        let ctes = std::mem::take(&mut self.ctes);
        let rel = self.rel_from_range(rv);
        self.ctes = ctes;
        rel
    }

    fn rel_from_range(&mut self, rv: &RangeVar) -> Rel {
        let alias = rv
            .alias
            .as_ref()
            .map(|a| a.aliasname.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| rv.relname.clone());
        if rv.schemaname.is_empty()
            && let Some(cols) = self.ctes.get(&rv.relname.to_ascii_lowercase())
        {
            return Rel {
                schema: String::new(),
                name: rv.relname.clone(),
                alias,
                kind: RelKind::Derived(cols.clone()),
            };
        }
        let schema = if !rv.schemaname.is_empty() {
            rv.schemaname.clone()
        } else if let Some(schema) = self.schema_of.get(&rv.relname) {
            schema.clone()
        } else {
            // Caller resolves this through search_path and re-analyzes.
            if !self.unqualified.contains(&rv.relname) {
                self.unqualified.push(rv.relname.clone());
            }
            "public".to_owned()
        };
        let key = format!(
            "{}.{}",
            schema.to_ascii_lowercase(),
            rv.relname.to_ascii_lowercase()
        );
        // PostgreSQL's own views are described by `DIAGNOSTIC_COLUMNS`.
        if schema != "pg_catalog" && self.views.contains_key(&key) {
            return self.expand_view(&key, &schema, &rv.relname, alias);
        }
        Rel {
            schema,
            name: rv.relname.clone(),
            alias,
            kind: RelKind::Table,
        }
    }

    /// Bind a view as the columns of its query. A cycle, a denylisted call
    /// inside the view, or a body we cannot parse fails closed.
    fn expand_view(&mut self, key: &str, schema: &str, name: &str, alias: String) -> Rel {
        let opaque = Rel {
            schema: schema.to_owned(),
            name: name.to_owned(),
            alias: alias.clone(),
            kind: RelKind::Opaque { tainted: true },
        };
        if self.view_stack.iter().any(|seen| seen == key) {
            self.rejections.push(format!(
                "refusing cyclic view {key}: its output could not be classified"
            ));
            return opaque;
        }
        let Some(body) = self.views.get(key).cloned() else {
            return opaque;
        };
        if let Err(err) = crate::sql::reject_dangerous_calls(&body.sql) {
            self.rejections
                .push(format!("view {key} is blocked: {err}"));
            return opaque;
        }
        let parsed = match parse_statement(body.sql.trim()) {
            Ok(parsed) => parsed,
            Err(err) => {
                self.rejections.push(format!(
                    "refusing view {key}: could not parse its query ({err})"
                ));
                return opaque;
            }
        };
        self.view_stack.push(key.to_owned());
        let mut cols = Vec::new();
        let mut saw_select = false;
        for stmt in &parsed.protobuf.stmts {
            if let Some(NodeEnum::SelectStmt(sel)) =
                stmt.stmt.as_ref().and_then(|n| n.node.as_ref())
            {
                saw_select = true;
                cols = self.analyze_select(sel, &[], false);
            }
        }
        self.view_stack.pop();
        if !saw_select {
            self.rejections
                .push(format!("refusing view {key}: its query is not a SELECT"));
            return opaque;
        }
        if !body.columns.is_empty() && body.columns.len() == cols.len() {
            for (col, name) in cols.iter_mut().zip(&body.columns) {
                col.name = name.clone();
            }
        }
        for col in &mut cols {
            // `pii_columns` can name a column of the view itself.
            col.tainted |= is_pii_column(&self.filter.pii_columns, schema, name, &col.name);
        }
        Rel {
            schema: schema.to_owned(),
            name: name.to_owned(),
            alias,
            kind: RelKind::Derived(cols),
        }
    }

    fn analyze_target(&mut self, rt: &ResTarget, scope: &[Rel], export: bool) -> Vec<DerivedCol> {
        let Some(val) = rt.val.as_ref() else {
            return Vec::new();
        };
        if let ExprKind::Star(idxs) = self.eval_expr(val, scope) {
            let mut cols = Vec::new();
            for idx in idxs {
                if let Some(rel) = scope.get(idx) {
                    cols.extend(self.star_cols(rel));
                }
            }
            if export {
                for col in &cols {
                    if col.tainted {
                        self.push_redact(&col.name);
                    } else if col.unmasked {
                        self.unmasked_out.push(col.name.clone());
                    }
                }
            }
            return cols;
        }
        let kind = self.eval_expr(val, scope);
        let tainted = self.kind_taints(kind, scope);
        let unmasked = !tainted && self.column_ref_unmasked(val, scope);
        let name = if rt.name.is_empty() {
            expr_name(val)
        } else {
            rt.name.clone()
        };
        if export && tainted {
            self.push_redact(&name);
        } else if export && unmasked {
            self.unmasked_out.push(name.clone());
        }
        vec![DerivedCol {
            name,
            tainted,
            unmasked,
        }]
    }

    /// True when `val` is a plain column reference whose source is an
    /// unmasked table column, or a derived column that is itself unmasked.
    /// An unqualified name must be unmasked in every relation that could
    /// own it. Always false with no `unmask` entries.
    fn column_ref_unmasked(&self, val: &Node, scope: &[Rel]) -> bool {
        if self.unmask.is_empty() {
            return false;
        }
        let Some(NodeEnum::ColumnRef(col)) = val.node.as_ref() else {
            return false;
        };
        let parts: Option<Vec<&str>> = col
            .fields
            .iter()
            .map(|f| match f.node.as_ref() {
                Some(NodeEnum::String(s)) => Some(s.sval.as_str()),
                _ => None,
            })
            .collect();
        let Some(parts) = parts else {
            return false;
        };
        match parts.as_slice() {
            [name] => {
                let mut owners = 0;
                for rel in scope {
                    if !self.rel_may_own(rel, name) {
                        continue;
                    }
                    owners += 1;
                    if !self.rel_column_unmasked(rel, name) {
                        return false;
                    }
                }
                owners > 0
            }
            [rel, column] => find_rel(scope, rel)
                .is_some_and(|idx| self.rel_column_unmasked(&scope[idx], column)),
            [schema, rel, column] => find_qualified(scope, schema, rel)
                .is_some_and(|idx| self.rel_column_unmasked(&scope[idx], column)),
            _ => false,
        }
    }

    /// Could `rel` supply an unqualified column called `column`?
    fn rel_may_own(&self, rel: &Rel, column: &str) -> bool {
        match &rel.kind {
            RelKind::Derived(cols) => cols.iter().any(|c| c.name.eq_ignore_ascii_case(column)),
            RelKind::Opaque { .. } => true,
            RelKind::Table => self
                .known_columns(rel)
                .is_none_or(|cols| cols.iter().any(|c| c.eq_ignore_ascii_case(column))),
        }
    }

    fn rel_column_unmasked(&self, rel: &Rel, column: &str) -> bool {
        match &rel.kind {
            RelKind::Table => self.table_column_unmasked(rel, column),
            RelKind::Derived(cols) => cols
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(column))
                .is_some_and(|c| c.unmasked && !c.tainted),
            RelKind::Opaque { .. } => false,
        }
    }

    fn table_column_unmasked(&self, rel: &Rel, column: &str) -> bool {
        !self.unmask.is_empty()
            && is_unmasked_column(self.filter, self.unmask, &rel.schema, &rel.name, column)
    }

    /// Name heuristics for a column of table `rel`, minus unmasked columns.
    fn table_name_is_sensitive(&self, rel: &Rel, column: &str) -> bool {
        self.filter.name_is_sensitive(column) && !self.table_column_unmasked(rel, column)
    }

    fn kind_taints(&mut self, kind: ExprKind, scope: &[Rel]) -> bool {
        match kind {
            ExprKind::Value => false,
            ExprKind::Tainted => true,
            ExprKind::Star(idxs) => {
                let mut leaks = false;
                for idx in idxs {
                    if let Some(rel) = scope.get(idx)
                        && self.leaks_whole_row(rel)
                    {
                        self.note_whole_row(rel);
                        leaks = true;
                    }
                }
                leaks
            }
            ExprKind::WholeRow(idx) => scope.get(idx).is_some_and(|rel| {
                let leaks = self.leaks_whole_row(rel);
                if leaks {
                    self.note_whole_row(rel);
                }
                leaks
            }),
        }
    }

    fn eval_expr(&mut self, node: &Node, scope: &[Rel]) -> ExprKind {
        let Some(inner) = node.node.as_ref() else {
            return ExprKind::Value;
        };
        match inner {
            NodeEnum::ColumnRef(col) => self.eval_column(col, scope),
            NodeEnum::FuncCall(func) => self.eval_func(func, scope),
            NodeEnum::AExpr(expr) => {
                let left = expr
                    .lexpr
                    .as_ref()
                    .map(|n| self.eval_expr(n, scope))
                    .unwrap_or(ExprKind::Value);
                let right = expr
                    .rexpr
                    .as_ref()
                    .map(|n| self.eval_expr(n, scope))
                    .unwrap_or(ExprKind::Value);
                self.fold_kinds([left, right], scope)
            }
            NodeEnum::BoolExpr(expr) => {
                let kinds = expr
                    .args
                    .iter()
                    .map(|n| self.eval_expr(n, scope))
                    .collect::<Vec<_>>();
                self.fold_kinds(kinds, scope)
            }
            NodeEnum::TypeCast(cast) => cast
                .arg
                .as_ref()
                .map(|n| self.eval_expr(n, scope))
                .unwrap_or(ExprKind::Value),
            NodeEnum::CollateClause(col) => col
                .arg
                .as_ref()
                .map(|n| self.eval_expr(n, scope))
                .unwrap_or(ExprKind::Value),
            NodeEnum::CoalesceExpr(expr) => {
                let kinds = expr
                    .args
                    .iter()
                    .map(|n| self.eval_expr(n, scope))
                    .collect::<Vec<_>>();
                self.fold_kinds(kinds, scope)
            }
            NodeEnum::NullTest(test) => test
                .arg
                .as_ref()
                .map(|n| self.eval_expr(n, scope))
                .unwrap_or(ExprKind::Value),
            NodeEnum::BooleanTest(test) => test
                .arg
                .as_ref()
                .map(|n| self.eval_expr(n, scope))
                .unwrap_or(ExprKind::Value),
            NodeEnum::CaseExpr(expr) => self.eval_case(expr, scope),
            NodeEnum::CaseWhen(when) => self.eval_when(when, scope),
            NodeEnum::RowExpr(row) => self.eval_row(row, scope),
            NodeEnum::SubLink(sub) => self.eval_sublink(sub, scope),
            NodeEnum::AIndirection(ind) => {
                let base = ind
                    .arg
                    .as_ref()
                    .map(|n| self.eval_expr(n, scope))
                    .unwrap_or(ExprKind::Value);
                if let ExprKind::WholeRow(idx) = base
                    && let Some(field) = ind.indirection.iter().find_map(node_str)
                    && idx < scope.len()
                {
                    return self.column_of(scope, idx, field);
                }
                let extra = ind
                    .indirection
                    .iter()
                    .map(|n| self.eval_expr(n, scope))
                    .collect::<Vec<_>>();
                self.fold_kinds(std::iter::once(base).chain(extra), scope)
            }
            NodeEnum::AIndices(idx) => {
                let kinds = [idx.lidx.as_ref(), idx.uidx.as_ref()]
                    .into_iter()
                    .flatten()
                    .map(|n| self.eval_expr(n, scope))
                    .collect::<Vec<_>>();
                self.fold_kinds(kinds, scope)
            }
            NodeEnum::ArrayExpr(expr) => {
                let kinds = expr
                    .elements
                    .iter()
                    .map(|n| self.eval_expr(n, scope))
                    .collect::<Vec<_>>();
                self.fold_kinds(kinds, scope)
            }
            NodeEnum::NullIfExpr(expr) => {
                let kinds = expr
                    .args
                    .iter()
                    .map(|n| self.eval_expr(n, scope))
                    .collect::<Vec<_>>();
                self.fold_kinds(kinds, scope)
            }
            NodeEnum::XmlExpr(expr) => {
                let kinds = expr
                    .named_args
                    .iter()
                    .chain(expr.args.iter())
                    .map(|n| self.eval_expr(n, scope))
                    .collect::<Vec<_>>();
                self.fold_kinds(kinds, scope)
            }
            NodeEnum::MinMaxExpr(expr) => {
                let kinds = expr
                    .args
                    .iter()
                    .map(|n| self.eval_expr(n, scope))
                    .collect::<Vec<_>>();
                self.fold_kinds(kinds, scope)
            }
            NodeEnum::AArrayExpr(expr) => {
                let kinds = expr
                    .elements
                    .iter()
                    .map(|n| self.eval_expr(n, scope))
                    .collect::<Vec<_>>();
                self.fold_kinds(kinds, scope)
            }
            NodeEnum::AConst(_) | NodeEnum::ParamRef(_) | NodeEnum::SqlvalueFunction(_) => {
                ExprKind::Value
            }
            // Anything not modelled above (`xmlelement`, `JSON_OBJECT`,
            // `IS JSON`, …): fold every column reference and subquery beneath
            // it, so an unmodelled wrapper cannot launder a sensitive value.
            other => self.eval_descendants(other, scope),
        }
    }

    /// `NodeEnum::nodes()` does not descend into every expression type (for
    /// example `XmlExpr`), so walk the node's serde form instead, which covers
    /// every field. A subquery inside an unmodelled node is not analyzed and
    /// is treated as sensitive.
    fn eval_descendants(&mut self, node: &NodeEnum, scope: &[Rel]) -> ExprKind {
        let Ok(json) = serde_json::to_value(node) else {
            return ExprKind::Tainted;
        };
        let mut refs = Vec::new();
        let mut opaque = false;
        collect_column_refs(&json, &mut refs, &mut opaque);
        if opaque {
            return ExprKind::Tainted;
        }
        let kinds = refs
            .iter()
            .map(|col| self.eval_column(col, scope))
            .collect::<Vec<_>>();
        self.fold_kinds(kinds, scope)
    }

    fn eval_case(&mut self, expr: &CaseExpr, scope: &[Rel]) -> ExprKind {
        let mut kinds = Vec::new();
        if let Some(arg) = &expr.arg {
            kinds.push(self.eval_expr(arg, scope));
        }
        for when in &expr.args {
            kinds.push(self.eval_expr(when, scope));
        }
        if let Some(def) = &expr.defresult {
            kinds.push(self.eval_expr(def, scope));
        }
        self.fold_kinds(kinds, scope)
    }

    fn eval_when(&mut self, when: &CaseWhen, scope: &[Rel]) -> ExprKind {
        let mut kinds = Vec::new();
        if let Some(expr) = &when.expr {
            kinds.push(self.eval_expr(expr, scope));
        }
        if let Some(result) = &when.result {
            kinds.push(self.eval_expr(result, scope));
        }
        self.fold_kinds(kinds, scope)
    }

    fn eval_row(&mut self, row: &RowExpr, scope: &[Rel]) -> ExprKind {
        let kinds = row
            .args
            .iter()
            .map(|n| self.eval_expr(n, scope))
            .collect::<Vec<_>>();
        self.fold_kinds(kinds, scope)
    }

    fn eval_sublink(&mut self, sub: &SubLink, scope: &[Rel]) -> ExprKind {
        let mut tainted = false;
        if let Some(test) = &sub.testexpr
            && matches!(self.eval_expr(test, scope), ExprKind::Tainted)
        {
            tainted = true;
        }
        if let Some(query) = &sub.subselect
            && let Some(NodeEnum::SelectStmt(sel)) = query.node.as_ref()
        {
            let cols = self.analyze_select(sel, scope, false);
            if cols.iter().any(|c| c.tainted) {
                tainted = true;
            }
        }
        if tainted {
            ExprKind::Tainted
        } else {
            ExprKind::Value
        }
    }

    fn eval_func(&mut self, func: &FuncCall, scope: &[Rel]) -> ExprKind {
        if func.agg_star {
            return ExprKind::Value;
        }
        // count(email) says how many rows have an email, not what it is.
        let builtin = func.funcname.len() == 1
            || func.funcname.first().and_then(node_str) == Some("pg_catalog");
        if builtin && func_name(func).is_some_and(|n| n.eq_ignore_ascii_case("count")) {
            return ExprKind::Value;
        }
        if func_name(func).is_some_and(|name| self.returns_query_text(&name)) {
            return ExprKind::Tainted;
        }
        let mut kinds = Vec::new();
        for arg in func.args.iter().chain(func.agg_order.iter()) {
            kinds.push(self.eval_expr(arg, scope));
        }
        if let Some(filter) = &func.agg_filter {
            kinds.push(self.eval_expr(filter, scope));
        }
        let name = func_name(func).unwrap_or_default();
        if WHOLE_ROW_FUNCS
            .iter()
            .any(|f| f.eq_ignore_ascii_case(&name))
        {
            for kind in &kinds {
                match kind {
                    ExprKind::WholeRow(idx) => {
                        if let Some(rel) = scope.get(*idx) {
                            self.note_whole_row(rel);
                        }
                    }
                    ExprKind::Star(idxs) => {
                        for idx in idxs {
                            if let Some(rel) = scope.get(*idx) {
                                self.note_whole_row(rel);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        self.fold_kinds(kinds, scope)
    }

    /// Scalar fold. A whole-row or star argument taints the result when the
    /// relation carries sensitive columns (and records a rejection / unresolved
    /// relation). A clean composite does not.
    fn fold_kinds(&mut self, kinds: impl IntoIterator<Item = ExprKind>, scope: &[Rel]) -> ExprKind {
        let mut tainted = false;
        for kind in kinds {
            match kind {
                ExprKind::Value => {}
                ExprKind::Tainted => tainted = true,
                ExprKind::Star(idxs) => {
                    for idx in idxs {
                        if let Some(rel) = scope.get(idx)
                            && self.leaks_whole_row(rel)
                        {
                            self.note_whole_row(rel);
                            tainted = true;
                        }
                    }
                }
                ExprKind::WholeRow(idx) => {
                    if let Some(rel) = scope.get(idx)
                        && self.leaks_whole_row(rel)
                    {
                        self.note_whole_row(rel);
                        tainted = true;
                    }
                }
            }
        }
        if tainted {
            ExprKind::Tainted
        } else {
            ExprKind::Value
        }
    }

    fn eval_column(&self, col: &ColumnRef, scope: &[Rel]) -> ExprKind {
        let mut parts: Vec<Option<&str>> = Vec::new();
        let mut star_at = None;
        for (i, field) in col.fields.iter().enumerate() {
            match field.node.as_ref() {
                Some(NodeEnum::AStar(_)) => star_at = Some(i),
                Some(NodeEnum::String(s)) => parts.push(Some(s.sval.as_str())),
                _ => parts.push(None),
            }
        }
        if star_at == Some(0) && parts.is_empty() {
            return ExprKind::Star((0..scope.len()).collect());
        }
        if star_at == Some(parts.len()) {
            return match parts.as_slice() {
                [Some(rel)] => self.star_of_ident(scope, rel),
                [Some(schema), Some(name)] => self.star_of_qualified(scope, schema, name),
                _ => ExprKind::Star((0..scope.len()).collect()),
            };
        }
        match parts.as_slice() {
            [Some(name)] => self.resolve_unqualified(scope, name),
            [Some(rel), Some(column)] => self.resolve_qualified(scope, rel, column),
            [Some(schema), Some(rel), Some(column)] => {
                self.resolve_schema_column(scope, schema, rel, column)
            }
            _ => ExprKind::Value,
        }
    }

    fn star_of_ident(&self, scope: &[Rel], ident: &str) -> ExprKind {
        match find_rel(scope, ident) {
            Some(idx) => ExprKind::Star(vec![idx]),
            None => ExprKind::Star((0..scope.len()).collect()),
        }
    }

    fn star_of_qualified(&self, scope: &[Rel], schema: &str, name: &str) -> ExprKind {
        match find_qualified(scope, schema, name) {
            Some(idx) => ExprKind::Star(vec![idx]),
            None => ExprKind::Value,
        }
    }

    fn resolve_unqualified(&self, scope: &[Rel], name: &str) -> ExprKind {
        let mut tainted = false;
        let mut found_column = false;
        let mut whole = None;
        for (idx, rel) in scope.iter().enumerate() {
            match self.lookup_column(rel, name) {
                ColumnLookup::Sensitive => {
                    tainted = true;
                    found_column = true;
                }
                ColumnLookup::Plain => found_column = true,
                ColumnLookup::Unknown => {
                    if self.unknown_name_is_sensitive(rel, name) {
                        tainted = true;
                        found_column = true;
                    }
                }
            }
            if rel.alias.eq_ignore_ascii_case(name) && !self.rel_has_known_column(rel, name) {
                whole = Some(idx);
            }
        }
        if tainted {
            ExprKind::Tainted
        } else if found_column {
            ExprKind::Value
        } else if let Some(idx) = whole {
            ExprKind::WholeRow(idx)
        } else {
            ExprKind::Value
        }
    }

    fn resolve_qualified(&self, scope: &[Rel], rel_name: &str, column: &str) -> ExprKind {
        let Some(idx) = find_rel(scope, rel_name) else {
            // Such as the alias in `JOIN … USING (…) AS x`: any relation here
            // may supply the column.
            if self.filter.name_is_sensitive(column) {
                return ExprKind::Tainted;
            }
            return self.resolve_unqualified(scope, column);
        };
        if column == "*" {
            return ExprKind::Star(vec![idx]);
        }
        self.column_of(scope, idx, column)
    }

    fn resolve_schema_column(
        &self,
        scope: &[Rel],
        schema: &str,
        rel_name: &str,
        column: &str,
    ) -> ExprKind {
        let Some(idx) = find_qualified(scope, schema, rel_name) else {
            return ExprKind::Value;
        };
        self.column_of(scope, idx, column)
    }

    /// `x.column`, or `column(x)` when `x` has no such column and a function
    /// of that name takes a row.
    fn column_of(&self, scope: &[Rel], idx: usize, column: &str) -> ExprKind {
        let rel = &scope[idx];
        let names_function =
            self.row_functions.contains(column) || BUILTIN_ROW_FUNCTIONS.contains(&column);
        if names_function
            && !matches!(rel.kind, RelKind::Opaque { .. })
            && matches!(self.lookup_column(rel, column), ColumnLookup::Unknown)
        {
            return ExprKind::WholeRow(idx);
        }
        self.sensitivity_of_column(rel, column)
    }

    fn sensitivity_of_column(&self, rel: &Rel, column: &str) -> ExprKind {
        match self.lookup_column(rel, column) {
            ColumnLookup::Sensitive => ExprKind::Tainted,
            ColumnLookup::Plain => ExprKind::Value,
            ColumnLookup::Unknown => {
                if self.unknown_name_is_sensitive(rel, column) {
                    ExprKind::Tainted
                } else {
                    ExprKind::Value
                }
            }
        }
    }

    fn lookup_column(&self, rel: &Rel, column: &str) -> ColumnLookup {
        match &rel.kind {
            RelKind::Opaque { tainted: true } => ColumnLookup::Sensitive,
            RelKind::Opaque { tainted: false } => ColumnLookup::Unknown,
            RelKind::Derived(cols) => {
                match cols.iter().find(|c| c.name.eq_ignore_ascii_case(column)) {
                    Some(col) if self.derived_is_sensitive(col) => ColumnLookup::Sensitive,
                    Some(_) => ColumnLookup::Plain,
                    None => ColumnLookup::Unknown,
                }
            }
            RelKind::Table => {
                if is_pii_column(&self.filter.pii_columns, &rel.schema, &rel.name, column) {
                    return ColumnLookup::Sensitive;
                }
                match self.known_columns(rel) {
                    Some(cols) => {
                        if cols.iter().any(|c| c.eq_ignore_ascii_case(column)) {
                            if self.table_name_is_sensitive(rel, column) {
                                ColumnLookup::Sensitive
                            } else {
                                ColumnLookup::Plain
                            }
                        } else {
                            ColumnLookup::Unknown
                        }
                    }
                    None => ColumnLookup::Unknown,
                }
            }
        }
    }

    fn unknown_name_is_sensitive(&self, rel: &Rel, column: &str) -> bool {
        if !matches!(rel.kind, RelKind::Table) {
            return false;
        }
        if self.known_columns(rel).is_some() {
            return false;
        }
        is_pii_column(&self.filter.pii_columns, &rel.schema, &rel.name, column)
            || self.table_name_is_sensitive(rel, column)
    }

    fn rel_has_known_column(&self, rel: &Rel, column: &str) -> bool {
        match &rel.kind {
            RelKind::Derived(cols) => cols.iter().any(|c| c.name.eq_ignore_ascii_case(column)),
            RelKind::Opaque { .. } => false,
            RelKind::Table => self
                .known_columns(rel)
                .is_some_and(|cols| cols.iter().any(|c| c.eq_ignore_ascii_case(column))),
        }
    }

    fn known_columns(&self, rel: &Rel) -> Option<Vec<String>> {
        let cols: Vec<String> = self
            .known
            .iter()
            .filter(|c| eq_ident(&c.schema, &rel.schema) && eq_ident(&c.table, &rel.name))
            .map(|c| c.column.clone())
            .collect();
        if cols.is_empty() { None } else { Some(cols) }
    }

    fn derived_is_sensitive(&self, col: &DerivedCol) -> bool {
        if col.tainted {
            return true;
        }
        if col.unmasked {
            // Only the secret-name heuristic still applies to the name.
            return self.filter.sensitive_name_heuristics
                && crate::filter::is_sensitive_column_name(&col.name);
        }
        self.filter.name_is_sensitive(&col.name)
    }

    fn relation_sensitivity(&self, rel: &Rel) -> Sensitivity {
        match &rel.kind {
            RelKind::Derived(cols) => {
                let names: Vec<String> = cols
                    .iter()
                    .filter(|c| self.derived_is_sensitive(c))
                    .map(|c| c.name.clone())
                    .collect();
                if names.is_empty() {
                    Sensitivity::Clean
                } else {
                    Sensitivity::Names(names)
                }
            }
            RelKind::Opaque { tainted: false } => Sensitivity::Clean,
            RelKind::Opaque { tainted: true } => {
                Sensitivity::Names(vec![OPAQUE_SENSITIVE_COLUMNS.to_owned()])
            }
            RelKind::Table => {
                let pii = configured_pii_names(&self.filter.pii_columns, &rel.schema, &rel.name)
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                match self.known_columns(rel) {
                    Some(cols) => {
                        let mut names: Vec<String> = cols
                            .iter()
                            .filter(|c| {
                                pii.iter().any(|p| p.eq_ignore_ascii_case(c))
                                    || self.table_name_is_sensitive(rel, c)
                            })
                            .cloned()
                            .collect();
                        for p in &pii {
                            if !names.iter().any(|n| n.eq_ignore_ascii_case(p)) {
                                names.push(p.clone());
                            }
                        }
                        if names.is_empty() {
                            Sensitivity::Clean
                        } else {
                            Sensitivity::Names(names)
                        }
                    }
                    None if self.filter.name_heuristics_enabled() => {
                        Sensitivity::Unresolved { also: pii }
                    }
                    None if !pii.is_empty() => Sensitivity::Names(pii),
                    None => Sensitivity::Clean,
                }
            }
        }
    }

    fn leaks_whole_row(&self, rel: &Rel) -> bool {
        !matches!(self.relation_sensitivity(rel), Sensitivity::Clean)
    }

    fn note_whole_row(&mut self, rel: &Rel) {
        match self.relation_sensitivity(rel) {
            Sensitivity::Clean => {}
            Sensitivity::Names(names) => self.push_rejection(rel, &names),
            Sensitivity::Unresolved { also } if !also.is_empty() => {
                self.push_rejection(rel, &also);
                self.push_unresolved(rel);
            }
            Sensitivity::Unresolved { .. } => self.push_unresolved(rel),
        }
    }

    fn star_cols(&mut self, rel: &Rel) -> Vec<DerivedCol> {
        if let RelKind::Opaque { tainted } = rel.kind {
            // Output names are unknown, so a sensitive opaque relation cannot
            // be redacted column by column; refuse it instead.
            if tainted {
                self.note_whole_row(rel);
            }
            return Vec::new();
        }
        if !self.has_column_list(rel) {
            // An incomplete list would shift every column after it.
            self.push_unresolved(rel);
        }
        match self.relation_sensitivity(rel) {
            Sensitivity::Clean => self
                .all_columns(rel)
                .into_iter()
                .map(|name| {
                    let unmasked = self.rel_column_unmasked(rel, &name);
                    DerivedCol {
                        name,
                        tainted: false,
                        unmasked,
                    }
                })
                .collect(),
            Sensitivity::Names(sensitive) => self.expand_named(rel, &sensitive),
            Sensitivity::Unresolved { also } => {
                self.push_unresolved(rel);
                also.into_iter()
                    .map(|name| DerivedCol {
                        name,
                        tainted: true,
                        unmasked: false,
                    })
                    .collect()
            }
        }
    }

    fn expand_named(&self, rel: &Rel, sensitive: &[String]) -> Vec<DerivedCol> {
        let all = self.all_columns(rel);
        if all.is_empty() {
            return sensitive
                .iter()
                .map(|name| DerivedCol {
                    name: name.clone(),
                    tainted: true,
                    unmasked: false,
                })
                .collect();
        }
        all.into_iter()
            .map(|name| {
                let tainted = sensitive.iter().any(|s| s.eq_ignore_ascii_case(&name));
                let unmasked = !tainted && self.rel_column_unmasked(rel, &name);
                DerivedCol {
                    name,
                    tainted,
                    unmasked,
                }
            })
            .collect()
    }

    fn all_columns(&self, rel: &Rel) -> Vec<String> {
        match &rel.kind {
            RelKind::Derived(cols) => cols.iter().map(|c| c.name.clone()).collect(),
            RelKind::Opaque { .. } => Vec::new(),
            RelKind::Table => self.known_columns(rel).unwrap_or_default(),
        }
    }

    fn push_redact(&mut self, name: &str) {
        if !self.redact.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            self.redact.push(name.to_owned());
        }
    }

    fn push_unresolved(&mut self, rel: &Rel) {
        if !matches!(rel.kind, RelKind::Table) {
            return;
        }
        if self
            .unresolved
            .iter()
            .any(|u| eq_ident(&u.schema, &rel.schema) && eq_ident(&u.name, &rel.name))
        {
            return;
        }
        self.unresolved.push(UnresolvedRelation {
            schema: rel.schema.clone(),
            name: rel.name.clone(),
        });
    }

    fn push_rejection(&mut self, rel: &Rel, names: &[String]) {
        let mut names = names.to_vec();
        names.sort_by_key(|name| name.to_ascii_lowercase());
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        let label = if rel.schema.is_empty() {
            rel.alias.clone()
        } else {
            format!("{}.{}", rel.schema, rel.name)
        };
        let msg = format!(
            "whole-row reference to {label} includes sensitive columns: {}",
            names.join(", ")
        );
        if !self.rejections.contains(&msg) {
            self.rejections.push(msg);
        }
    }
}

enum ColumnLookup {
    Sensitive,
    Plain,
    Unknown,
}

fn is_set_operation(op: i32) -> bool {
    op == pg_query::protobuf::SetOperation::SetopUnion as i32
        || op == pg_query::protobuf::SetOperation::SetopIntersect as i32
        || op == pg_query::protobuf::SetOperation::SetopExcept as i32
}

fn merge_union(mut left: Vec<DerivedCol>, right: Vec<DerivedCol>) -> Vec<DerivedCol> {
    for (idx, col) in right.into_iter().enumerate() {
        if let Some(existing) = left.get_mut(idx) {
            existing.tainted |= col.tainted;
            existing.unmasked &= col.unmasked;
        } else {
            left.push(col);
        }
    }
    left
}

fn apply_cte_aliases(cte: &CommonTableExpr, mut cols: Vec<DerivedCol>) -> Vec<DerivedCol> {
    apply_alias_colnames(&cte.aliascolnames, &mut cols);
    cols
}

fn apply_alias_colnames(aliases: &[Node], cols: &mut [DerivedCol]) {
    for (idx, alias) in aliases.iter().enumerate() {
        if let Some(name) = node_str(alias)
            && let Some(col) = cols.get_mut(idx)
        {
            col.name = name.to_owned();
        }
    }
}

fn find_rel(scope: &[Rel], ident: &str) -> Option<usize> {
    scope
        .iter()
        .position(|rel| rel.alias.eq_ignore_ascii_case(ident))
        .or_else(|| {
            scope
                .iter()
                .position(|rel| rel.name.eq_ignore_ascii_case(ident))
        })
}

fn find_qualified(scope: &[Rel], schema: &str, name: &str) -> Option<usize> {
    scope.iter().position(|rel| {
        eq_ident(&rel.schema, schema)
            && (rel.name.eq_ignore_ascii_case(name) || rel.alias.eq_ignore_ascii_case(name))
    })
}

/// Collect every `ColumnRef` in a serialized node tree. Sets `opaque` when a
/// subquery is found or a `ColumnRef` cannot be rebuilt.
fn collect_column_refs(value: &serde_json::Value, out: &mut Vec<ColumnRef>, opaque: &mut bool) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                match key.as_str() {
                    "ColumnRef" => match column_ref_from_json(child) {
                        Some(col) => out.push(col),
                        None => *opaque = true,
                    },
                    "SubLink" | "SelectStmt" => *opaque = true,
                    _ => collect_column_refs(child, out, opaque),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_column_refs(item, out, opaque);
            }
        }
        _ => {}
    }
}

fn column_ref_from_json(value: &serde_json::Value) -> Option<ColumnRef> {
    let mut fields = Vec::new();
    for field in value.get("fields")?.as_array()? {
        let inner = field.get("node")?;
        let node = if let Some(s) = inner.get("String") {
            NodeEnum::String(pg_query::protobuf::String {
                sval: s.get("sval")?.as_str()?.to_owned(),
            })
        } else if inner.get("AStar").is_some() {
            NodeEnum::AStar(pg_query::protobuf::AStar {})
        } else {
            return None;
        };
        fields.push(Node { node: Some(node) });
    }
    Some(ColumnRef {
        fields,
        location: 0,
    })
}

fn eq_ident(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn node_str(node: &Node) -> Option<&str> {
    match node.node.as_ref()? {
        NodeEnum::String(s) => Some(s.sval.as_str()),
        _ => None,
    }
}

fn func_name(func: &FuncCall) -> Option<String> {
    func.funcname.last().and_then(node_str).map(str::to_owned)
}

/// Result column name PostgreSQL gives an unaliased target. Redaction is by
/// output name, so this must agree with the server or a tainted column slips
/// through; callers still fail closed when a name is not found in the result.
fn expr_name(node: &Node) -> String {
    figure_colname(node)
        .map(|(name, _)| name)
        .unwrap_or_else(|| "?column?".to_owned())
}

/// Port of `FigureColnameInternal` (parse_target.c). The strength is 2 for a
/// real name and 1 for a fallback (`case`, a cast's type name) that an outer
/// cast or CASE may override.
fn figure_colname(node: &Node) -> Option<(String, u8)> {
    let strong = |name: &str| Some((name.to_owned(), 2));
    match node.node.as_ref()? {
        NodeEnum::ColumnRef(col) => col.fields.iter().rev().find_map(node_str).and_then(strong),
        NodeEnum::AIndirection(ind) => match ind.indirection.iter().rev().find_map(node_str) {
            Some(field) => strong(field),
            None => ind.arg.as_deref().and_then(figure_colname),
        },
        NodeEnum::FuncCall(func) => func_name(func).and_then(|name| strong(&name)),
        NodeEnum::AExpr(expr) if expr.kind == AExprKind::AexprNullif as i32 => strong("nullif"),
        NodeEnum::TypeCast(cast) => {
            let inner = cast.arg.as_deref().and_then(figure_colname);
            if inner.as_ref().is_some_and(|(_, strength)| *strength > 1) {
                return inner;
            }
            cast.type_name
                .as_ref()
                .and_then(|t| t.names.iter().rev().find_map(node_str))
                .map(|name| (name.to_owned(), 1))
                .or(inner)
        }
        NodeEnum::CollateClause(col) => col.arg.as_deref().and_then(figure_colname),
        NodeEnum::GroupingFunc(_) => strong("grouping"),
        NodeEnum::MergeSupportFunc(_) => strong("merge_action"),
        NodeEnum::SubLink(sub) => match SubLinkType::try_from(sub.sub_link_type) {
            Ok(SubLinkType::ExistsSublink) => strong("exists"),
            Ok(SubLinkType::ArraySublink) => strong("array"),
            Ok(SubLinkType::ExprSublink) => {
                let name = sub
                    .subselect
                    .as_deref()
                    .and_then(first_target_name)
                    .unwrap_or_else(|| "?column?".to_owned());
                Some((name, 2))
            }
            _ => None,
        },
        NodeEnum::CaseExpr(case) => {
            let def = case.defresult.as_deref().and_then(figure_colname);
            if def.as_ref().is_some_and(|(_, strength)| *strength > 1) {
                def
            } else {
                Some(("case".to_owned(), 1))
            }
        }
        NodeEnum::AArrayExpr(_) => strong("array"),
        NodeEnum::RowExpr(_) => strong("row"),
        NodeEnum::CoalesceExpr(_) => strong("coalesce"),
        NodeEnum::MinMaxExpr(expr) => match MinMaxOp::try_from(expr.op) {
            Ok(MinMaxOp::IsGreatest) => strong("greatest"),
            Ok(MinMaxOp::IsLeast) => strong("least"),
            _ => None,
        },
        NodeEnum::XmlExpr(expr) => match XmlExprOp::try_from(expr.op) {
            Ok(XmlExprOp::IsXmlconcat) => strong("xmlconcat"),
            Ok(XmlExprOp::IsXmlelement) => strong("xmlelement"),
            Ok(XmlExprOp::IsXmlforest) => strong("xmlforest"),
            Ok(XmlExprOp::IsXmlparse) => strong("xmlparse"),
            Ok(XmlExprOp::IsXmlpi) => strong("xmlpi"),
            Ok(XmlExprOp::IsXmlroot) => strong("xmlroot"),
            Ok(XmlExprOp::IsXmlserialize) => strong("xmlserialize"),
            _ => None,
        },
        NodeEnum::XmlSerialize(_) => strong("xmlserialize"),
        NodeEnum::JsonObjectConstructor(_) => strong("json_object"),
        NodeEnum::JsonArrayConstructor(_) | NodeEnum::JsonArrayQueryConstructor(_) => {
            strong("json_array")
        }
        NodeEnum::JsonObjectAgg(_) => strong("json_objectagg"),
        NodeEnum::JsonArrayAgg(_) => strong("json_arrayagg"),
        NodeEnum::JsonParseExpr(_) => strong("json"),
        NodeEnum::JsonScalarExpr(_) => strong("json_scalar"),
        NodeEnum::JsonSerializeExpr(_) => strong("json_serialize"),
        NodeEnum::JsonFuncExpr(expr) => match JsonExprOp::try_from(expr.op) {
            Ok(JsonExprOp::JsonExistsOp) => strong("json_exists"),
            Ok(JsonExprOp::JsonQueryOp) => strong("json_query"),
            Ok(JsonExprOp::JsonValueOp) => strong("json_value"),
            _ => None,
        },
        _ => None,
    }
}

/// Name of a scalar subquery's single output column (its leftmost arm for a
/// set operation), which PostgreSQL reuses as the outer column name.
fn first_target_name(node: &Node) -> Option<String> {
    let NodeEnum::SelectStmt(sel) = node.node.as_ref()? else {
        return None;
    };
    if is_set_operation(sel.op) {
        return sel.larg.as_ref().and_then(|larg| {
            first_target_name(&Node {
                node: Some(NodeEnum::SelectStmt(larg.clone())),
            })
        });
    }
    let NodeEnum::ResTarget(rt) = sel.target_list.first()?.node.as_ref()? else {
        return None;
    };
    if !rt.name.is_empty() {
        return Some(rt.name.clone());
    }
    Some(
        rt.val
            .as_deref()
            .map(expr_name)
            .unwrap_or_else(|| "?column?".to_owned()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pii_filter() -> PolicyFilter {
        PolicyFilter {
            pii_columns: vec!["public.users.email".into(), "public.users.phone".into()],
            ..Default::default()
        }
    }

    fn known_users() -> Vec<CatalogColumn> {
        ["email", "phone", "password_hash", "id"]
            .into_iter()
            .map(|column| CatalogColumn {
                schema: "public".into(),
                table: "users".into(),
                column: column.into(),
            })
            .collect()
    }

    fn redact(sql: &str) -> Vec<String> {
        analyze_output_lineage(sql, &pii_filter(), &known_users())
            .unwrap()
            .redact_names
    }

    #[test]
    fn alias_of_pii_column_is_redacted() {
        let names = redact("SELECT email AS contact FROM users");
        assert!(names.iter().any(|n| n == "contact"), "{names:?}");
    }

    #[test]
    fn function_wrapping_pii_is_redacted() {
        let names = redact("SELECT lower(email) FROM users");
        assert!(names.iter().any(|n| n == "lower"), "{names:?}");
    }

    #[test]
    fn concat_and_case_carry_taint() {
        assert!(
            redact("SELECT concat(email, phone) FROM users")
                .iter()
                .any(|n| n == "concat")
        );
        assert!(
            redact("SELECT CASE WHEN id = 1 THEN email ELSE phone END FROM users")
                .iter()
                .any(|n| n == "phone"),
            "PostgreSQL names a CASE after its ELSE column"
        );
    }

    #[test]
    fn subquery_and_cte_and_lateral_carry_taint() {
        assert!(
            redact("SELECT (SELECT email FROM users) AS contact")
                .iter()
                .any(|n| n == "contact"),
        );
        assert!(
            redact("WITH u AS (SELECT email FROM users) SELECT email AS contact FROM u")
                .iter()
                .any(|n| n == "contact"),
        );
        assert!(
            redact("SELECT l.contact FROM users u, LATERAL (SELECT u.email AS contact) l")
                .iter()
                .any(|n| n == "contact"),
        );
    }

    #[test]
    fn row_to_json_of_a_sensitive_relation_is_rejected() {
        let lineage = analyze_output_lineage(
            "SELECT row_to_json(u) FROM users u",
            &pii_filter(),
            &known_users(),
        )
        .unwrap();
        let msg = lineage.rejections.join(" ");
        assert!(
            msg.contains("password_hash") || msg.contains("email"),
            "{msg}"
        );
    }

    #[test]
    fn star_redacts_known_sensitive_columns() {
        let names = redact("SELECT * FROM users");
        for expected in ["email", "phone", "password_hash"] {
            assert!(names.iter().any(|n| n == expected), "{names:?}");
        }
        assert!(!names.iter().any(|n| n == "id"), "{names:?}");
    }

    #[test]
    fn heuristics_redact_password_hash_without_configured_pii() {
        let filter = PolicyFilter::default();
        let names =
            analyze_output_lineage("SELECT password_hash FROM users", &filter, &known_users())
                .unwrap()
                .redact_names;
        assert!(names.iter().any(|n| n == "password_hash"), "{names:?}");
    }

    #[test]
    fn heuristics_can_be_disabled() {
        let filter = PolicyFilter {
            sensitive_name_heuristics: false,
            ..Default::default()
        };
        let lineage =
            analyze_output_lineage("SELECT password_hash FROM users", &filter, &known_users())
                .unwrap();
        assert!(
            lineage.redact_names.is_empty(),
            "{:?}",
            lineage.redact_names
        );
        assert!(lineage.rejections.is_empty());
    }

    #[test]
    fn whole_row_without_catalog_is_unresolved_when_heuristics_are_on() {
        let lineage = analyze_output_lineage(
            "SELECT row_to_json(u) FROM users u",
            &PolicyFilter::default(),
            &[],
        )
        .unwrap();
        assert!(lineage.rejections.is_empty(), "{:?}", lineage.rejections);
        assert!(
            lineage
                .unresolved_whole_rows
                .iter()
                .any(|r| r.name == "users"),
            "{:?}",
            lineage.unresolved_whole_rows
        );
    }

    fn lineage(sql: &str) -> OutputLineage {
        analyze_output_lineage(sql, &pii_filter(), &known_users()).unwrap()
    }

    #[test]
    fn function_in_from_cannot_launder_a_whole_row() {
        let l = lineage(
            "SELECT kv.key, kv.value FROM users u \
             CROSS JOIN LATERAL jsonb_each_text(to_jsonb(u)) kv",
        );
        assert!(!l.rejections.is_empty(), "{l:?}");
    }

    #[test]
    fn function_in_from_fed_by_pii_taints_its_columns() {
        let l = lineage(
            "SELECT kv.value FROM users u, jsonb_each_text(jsonb_build_object('e', u.email)) kv",
        );
        assert!(l.redact_names.iter().any(|n| n == "value"), "{l:?}");
        let star = lineage(
            "SELECT kv.* FROM users u, jsonb_each_text(jsonb_build_object('e', u.email)) kv",
        );
        assert!(!star.rejections.is_empty(), "{star:?}");
    }

    #[test]
    fn clean_function_in_from_stays_clean() {
        let l = lineage("SELECT g FROM generate_series(1, 3) g");
        assert!(l.is_clean(), "{l:?}");
    }

    #[test]
    fn tablesample_relation_is_still_tracked() {
        assert_eq!(
            redact("SELECT email AS e FROM users TABLESAMPLE SYSTEM (50)"),
            vec!["e"]
        );
    }

    #[test]
    fn unaliased_outputs_use_postgres_column_names() {
        let cases = [
            (
                "SELECT (SELECT email AS contact FROM users LIMIT 1)",
                "contact",
            ),
            ("SELECT (SELECT email FROM users LIMIT 1)", "email"),
            (
                "SELECT CASE WHEN id > 0 THEN '' ELSE email END FROM users",
                "email",
            ),
            ("SELECT CASE WHEN id > 0 THEN email END FROM users", "case"),
            ("SELECT (email || '')::text FROM users", "text"),
            ("SELECT email::varchar FROM users", "email"),
            ("SELECT ARRAY[email] FROM users", "array"),
            ("SELECT xmlelement(name x, email) FROM users", "xmlelement"),
            ("SELECT greatest(email, 'z') FROM users", "greatest"),
            ("SELECT nullif(email, '') FROM users", "nullif"),
            ("SELECT email || '' FROM users", "?column?"),
        ];
        for (sql, expected) in cases {
            let names = redact(sql);
            assert!(names.iter().any(|n| n == expected), "{sql}: {names:?}");
        }
    }

    #[test]
    fn unqualified_relations_resolve_through_search_path() {
        let filter = PolicyFilter {
            pii_columns: vec!["customers.users.notes".into()],
            ..Default::default()
        };
        let sql = "SELECT notes AS c FROM users";
        let first = analyze_output_lineage(sql, &filter, &[]).unwrap();
        assert_eq!(first.unqualified_relations, vec!["users"]);
        assert!(first.redact_names.is_empty(), "{first:?}");

        let schemas = HashMap::from([("users".to_owned(), "customers".to_owned())]);
        let resolved = analyze_output_lineage_resolved(sql, &filter, &[], &schemas).unwrap();
        assert_eq!(resolved.redact_names, vec!["c"]);
        assert!(resolved.unqualified_relations.is_empty());
    }

    #[test]
    fn catalog_view_star_is_not_assumed_public() {
        let schemas = HashMap::from([("pg_tables".to_owned(), "pg_catalog".to_owned())]);
        let l = analyze_output_lineage_resolved(
            "SELECT * FROM pg_tables",
            &PolicyFilter::default(),
            &[],
            &schemas,
        )
        .unwrap();
        assert!(
            l.unresolved_whole_rows
                .iter()
                .all(|r| r.schema == "pg_catalog"),
            "{l:?}"
        );
    }

    #[test]
    fn recursive_cte_carries_taint_through_the_self_reference() {
        let names = redact(
            "WITH RECURSIVE r(n, e) AS (\
               SELECT 1, ''::text \
               UNION ALL SELECT n + 1, (SELECT email FROM users LIMIT 1) FROM r WHERE n < 2\
             ) SELECT e AS out FROM r",
        );
        assert!(names.iter().any(|n| n == "out"), "{names:?}");
    }

    #[test]
    fn explain_does_not_ask_for_column_redaction() {
        let l = lineage("EXPLAIN SELECT email AS contact FROM users");
        assert!(l.redact_names.is_empty(), "{l:?}");
    }

    #[test]
    fn ordinary_queries_are_not_rejected() {
        let cases = [
            "SELECT u.id, o.total FROM users u JOIN orders o ON o.user_id = u.id",
            "SELECT count(*) AS n, max(id) AS m FROM users",
            "SELECT (SELECT id FROM users LIMIT 1) AS i",
            "SELECT g FROM generate_series(1, 3) g",
            "SELECT g.n FROM generate_series(1, 3) AS g(n)",
            "SELECT id FROM users WHERE email = 'a@b.co'",
            "SELECT count(DISTINCT email) AS n FROM users",
        ];
        for sql in cases {
            let l = lineage(sql);
            assert!(l.rejections.is_empty(), "{sql}: {l:?}");
            assert!(l.redact_names.is_empty(), "{sql}: {l:?}");
            assert!(l.unresolved_whole_rows.is_empty(), "{sql}: {l:?}");
        }
    }

    #[test]
    fn count_is_clean_but_other_aggregates_and_lookalikes_are_not() {
        for sql in [
            "SELECT min(email) AS e FROM users",
            "SELECT string_agg(email, ',') AS e FROM users",
            "SELECT public.count(email) AS e FROM users",
        ] {
            let l = lineage(sql);
            assert!(l.redact_names.iter().any(|n| n == "e"), "{sql}: {l:?}");
        }
    }

    #[test]
    fn old_and_new_rows_in_returning_stay_masked() {
        for returning in [
            "old.email AS x",
            "new.email AS x",
            "WITH (OLD AS o, NEW AS n) o.email AS x, n.id",
            "WITH (OLD AS o) lower(o.email) AS x",
        ] {
            for sql in [
                format!("UPDATE users SET id = 2 RETURNING {returning}"),
                format!("DELETE FROM users RETURNING {returning}"),
                format!(
                    "MERGE INTO users USING t ON t.id = users.id \
                     WHEN MATCHED THEN DELETE RETURNING {returning}"
                ),
            ] {
                assert_eq!(redact(&sql), ["x"], "{sql}");
            }
        }
        assert!(redact("UPDATE users SET id = 2 RETURNING old.id AS x").is_empty());
        // The whole row would carry the masked columns inside one value.
        for row in ["row_to_json(old)", "to_jsonb(new)", "old"] {
            let sql = format!("UPDATE users SET id = 2 RETURNING {row} AS x");
            let found = analyze_output_lineage(&sql, &pii_filter(), &known_users()).unwrap();
            assert!(
                !found.rejections.is_empty() || found.redact_names == ["x"],
                "{sql}"
            );
        }
    }

    #[test]
    fn the_target_of_a_command_is_never_a_with_query() {
        let sql = "WITH users AS (SELECT 1 AS id) UPDATE users SET id = 2 RETURNING email AS x";
        assert_eq!(redact(sql), ["x"]);
    }

    #[test]
    fn returning_list_is_lineage_walked() {
        assert!(
            redact("INSERT INTO users (id, email) VALUES (1, 'a') RETURNING email")
                .iter()
                .any(|n| n == "email")
        );
        assert!(
            redact("UPDATE users SET id = 2 WHERE id = 1 RETURNING email AS contact")
                .iter()
                .any(|n| n == "contact")
        );
        assert!(
            redact("DELETE FROM users WHERE id = 1 RETURNING password_hash")
                .iter()
                .any(|n| n == "password_hash")
        );
        let clean = lineage("INSERT INTO users (id) VALUES (1) RETURNING id");
        assert!(clean.redact_names.is_empty(), "{clean:?}");
        assert!(clean.rejections.is_empty(), "{clean:?}");
    }

    #[test]
    fn view_expansion_carries_base_table_pii() {
        let mut views = HashMap::new();
        views.insert(
            "public.user_emails".into(),
            ViewBody {
                sql: "SELECT id, email FROM users".into(),
                columns: vec!["id".into(), "email".into()],
            },
        );
        let l = analyze_output_lineage_with_views(
            "SELECT email AS contact FROM user_emails",
            &pii_filter(),
            &known_users(),
            &HashMap::new(),
            &views,
        )
        .unwrap();
        assert!(l.redact_names.iter().any(|n| n == "contact"), "{l:?}");
        assert!(l.rejections.is_empty(), "{l:?}");
    }

    #[test]
    fn view_that_calls_a_denied_function_is_rejected() {
        let mut views = HashMap::new();
        views.insert(
            "public.leaky".into(),
            ViewBody {
                sql: "SELECT pg_read_file('/etc/passwd') AS body".into(),
                columns: vec!["body".into()],
            },
        );
        let l = analyze_output_lineage_with_views(
            "SELECT body FROM leaky",
            &pii_filter(),
            &[],
            &HashMap::new(),
            &views,
        )
        .unwrap();
        assert!(!l.rejections.is_empty(), "{l:?}");
    }

    // ---- unmask_columns ----

    fn unmask_entries() -> Vec<String> {
        vec![
            "customers.users.email".into(),
            "customers.users.password_hash".into(),
            "customers.users.phone".into(),
        ]
    }

    fn unmask_filter() -> PolicyFilter {
        PolicyFilter {
            // phone is both configured PII and listed in unmask: PII wins.
            pii_columns: vec!["customers.users.phone".into()],
            ..Default::default()
        }
    }

    fn unmask_run(sql: &str) -> UnmaskedLineage {
        analyze_output_lineage_with_unmask(
            sql,
            &unmask_filter(),
            &unmask_entries(),
            &[],
            &HashMap::new(),
            &HashMap::new(),
        )
        .unwrap()
    }

    fn masked(out: &UnmaskedLineage, name: &str) -> bool {
        out.lineage.redact_names.iter().any(|n| n == name)
    }

    fn shown(out: &UnmaskedLineage, name: &str) -> bool {
        !masked(out, name) && out.unmasked_names.iter().any(|n| n == name)
    }

    #[test]
    fn unmasked_column_visible_plain_alias_and_subquery() {
        let out = unmask_run("SELECT email FROM customers.users");
        assert!(shown(&out, "email"), "{out:?}");

        let out = unmask_run("SELECT u.email AS contact FROM customers.users u");
        assert!(shown(&out, "contact"), "{out:?}");

        let out = unmask_run("SELECT s.email FROM (SELECT email FROM customers.users) s");
        assert!(shown(&out, "email"), "{out:?}");

        let out = unmask_run(
            "WITH c AS (SELECT email AS e FROM customers.users) SELECT e AS email FROM c",
        );
        assert!(shown(&out, "email"), "{out:?}");
    }

    #[test]
    fn unmask_does_not_cover_siblings_secrets_or_configured_pii() {
        let out = unmask_run("SELECT email, first_name, password_hash, phone FROM customers.users");
        assert!(shown(&out, "email"), "{out:?}");
        // A sibling personal-data column is still masked by name.
        assert!(!out.unmasked_names.iter().any(|n| n == "first_name"));
        // Secrets listed in unmask stay masked.
        assert!(!out.unmasked_names.iter().any(|n| n == "password_hash"));
        // Configured PII listed in unmask stays masked.
        assert!(masked(&out, "phone"), "{out:?}");
        assert!(!out.unmasked_names.iter().any(|n| n == "phone"));
    }

    #[test]
    fn unmask_applies_per_table_and_to_plain_references_only() {
        // Same column name on another table is not unmasked.
        let out = unmask_run("SELECT email FROM crm.leads");
        assert!(masked(&out, "email"), "{out:?}");
        // An unqualified name two tables could own stays masked.
        let out = unmask_run("SELECT email FROM customers.users, crm.leads");
        assert!(masked(&out, "email"), "{out:?}");
        // An expression over the unmasked column is not a plain reference:
        // not tainted, but the name heuristic is not waived for its output.
        let out = unmask_run("SELECT lower(email) AS email FROM customers.users");
        assert!(!out.unmasked_names.iter().any(|n| n == "email"), "{out:?}");
        // Through a subquery an expression keeps its name heuristic.
        let out =
            unmask_run("SELECT s.email FROM (SELECT lower(email) AS email FROM customers.users) s");
        assert!(masked(&out, "email"), "{out:?}");
    }

    #[test]
    fn unmask_through_view() {
        let mut views = HashMap::new();
        views.insert(
            "customers.v_users".to_string(),
            ViewBody {
                sql: "SELECT id, email, first_name FROM customers.users".into(),
                columns: vec!["id".into(), "email".into(), "first_name".into()],
            },
        );
        let out = analyze_output_lineage_with_unmask(
            "SELECT email, first_name FROM customers.v_users",
            &unmask_filter(),
            &unmask_entries(),
            &[],
            &HashMap::new(),
            &views,
        )
        .unwrap();
        assert!(shown(&out, "email"), "{out:?}");
        assert!(!out.unmasked_names.iter().any(|n| n == "first_name"));
    }

    #[test]
    fn empty_unmask_matches_old_analysis() {
        for sql in [
            "SELECT email FROM customers.users",
            "SELECT s.email FROM (SELECT email FROM customers.users) s",
            "SELECT email AS contact, phone FROM customers.users",
        ] {
            let old = analyze_output_lineage_with_views(
                sql,
                &unmask_filter(),
                &[],
                &HashMap::new(),
                &HashMap::new(),
            )
            .unwrap();
            let new = analyze_output_lineage_with_unmask(
                sql,
                &unmask_filter(),
                &[],
                &[],
                &HashMap::new(),
                &HashMap::new(),
            )
            .unwrap();
            assert_eq!(old, new.lineage, "{sql}");
            assert!(new.unmasked_names.is_empty(), "{sql}");
        }
    }
}
