//! Cascade-delete planner and deterministic SQL builder.
//!
//! [`plan`] turns the foreign-key graph and the user's per-edge choices into
//! a [`PurgePlan`]: which tables lose rows, which foreign keys are detached
//! (`SET NULL`), how foreign-key cycles are broken, the staging order
//! (parents first) and the delete order (leaf to root, Kahn's algorithm).
//!
//! The SQL is built from the plan:
//!
//! * the root rows are pinned by key in `pg_temp._purge_0_<root>`, seeded
//!   with literal `VALUES` (the reviewed rows, never the filter again);
//! * every other deleted table gets `pg_temp._purge_<n>_<table>`, filled
//!   with `SELECT DISTINCT` joins against its parents' staging tables
//!   (`UNION` when several foreign keys lead to it, `WITH RECURSIVE` for a
//!   self-reference, a fixed-point loop for a cycle between tables);
//! * `UPDATE ... SET NULL / DEFAULT` steps (detaches, the constraints' own
//!   `SET NULL` / `SET DEFAULT`, cycle breaks) run before the deletes;
//! * one `DELETE ... USING <staging table>` per table, leaf to root, so the
//!   database's own cascades find nothing left to do and every table's row
//!   count is reported.
//!
//! Dependent rows are re-derived when the script runs, so rows added after
//! the preview are handled too (a dry run reports the new counts). The
//! same statements are used for the read-only preview, the dry run and the
//! real run. Output is byte-for-byte deterministic.

use std::collections::{BTreeSet, VecDeque};
use std::fmt::Write as _;

use super::ident::{MAX_IDENTIFIER_BYTES, quote_ident, quote_literal};
use crate::model::purge::{
    DeleteAction, EdgeOverride, FkAction, FkEdge, FkGraph, Impact, Overrides, PurgePlan, PurgeStep,
    RootKey, RowKey, SafetyWarning, Severity, StageUnit, UpdateReason,
};

/// Root keys per `INSERT ... VALUES` statement.
pub const SEED_CHUNK: usize = 1000;
/// Upper bound for the scan's row limit.
pub const MAX_ROOT_ROWS: usize = 100_000;
/// Default row limit for a scan.
pub const DEFAULT_ROOT_LIMIT: usize = 1000;
/// Default "large deletion" warning threshold.
pub const DEFAULT_LARGE_DELETE: u64 = 1000;

// ---- filter validation ---------------------------------------------------------

/// Check a user `WHERE` condition before it is wrapped as `WHERE (...)`:
/// no `;` outside strings, quoted identifiers and comments, balanced
/// parentheses, and every string / comment closed.
pub fn validate_filter(filter: &str) -> Result<(), String> {
    let b = filter.as_bytes();
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80;
    let mut depth = 0i32;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let mut nest = 1;
                i += 2;
                while nest > 0 {
                    match (b.get(i), b.get(i + 1)) {
                        (None, _) => return Err("unterminated /* comment".into()),
                        (Some(b'/'), Some(b'*')) => {
                            nest += 1;
                            i += 2;
                        }
                        (Some(b'*'), Some(b'/')) => {
                            nest -= 1;
                            i += 2;
                        }
                        _ => i += 1,
                    }
                }
                continue;
            }
            b'\'' => {
                let escapes =
                    i > 0 && matches!(b[i - 1], b'e' | b'E') && (i < 2 || !ident(b[i - 2]));
                i += 1;
                loop {
                    match b.get(i) {
                        None => return Err("unterminated string literal".into()),
                        Some(b'\\') if escapes => i += 2,
                        Some(b'\'') if b.get(i + 1) == Some(&b'\'') => i += 2,
                        Some(b'\'') => break,
                        Some(_) => i += 1,
                    }
                }
            }
            b'"' => {
                i += 1;
                loop {
                    match b.get(i) {
                        None => return Err("unterminated quoted identifier".into()),
                        Some(b'"') if b.get(i + 1) == Some(&b'"') => i += 2,
                        Some(b'"') => break,
                        Some(_) => i += 1,
                    }
                }
            }
            b'$' if i == 0 || !ident(b[i - 1]) => {
                // $tag$ ... $tag$ (a `$1` parameter is not a tag).
                let mut j = i + 1;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                let tag_ok = b.get(j) == Some(&b'$')
                    && b.get(i + 1)
                        .is_none_or(|c| !c.is_ascii_digit() || j == i + 1);
                if tag_ok {
                    let tag = &filter[i..=j];
                    match filter[j + 1..].find(tag) {
                        Some(end) => {
                            i = j + 1 + end + tag.len();
                            continue;
                        }
                        None => return Err("unterminated dollar-quoted string".into()),
                    }
                }
            }
            b';' => {
                return Err(
                    "the filter must be a single condition: ';' is not allowed outside quotes"
                        .into(),
                );
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth < 0 {
                    return Err("unbalanced parentheses: unexpected ')'".into());
                }
            }
            _ => {}
        }
        i += 1;
    }
    if depth != 0 {
        return Err("unbalanced parentheses: missing ')'".into());
    }
    Ok(())
}

// ---- planning ------------------------------------------------------------------

/// The action for `edge` given the user's overrides. `SetNull` is only
/// honoured for foreign keys whose columns all accept `NULL`.
pub fn effective_action(graph: &FkGraph, edge: usize, overrides: &Overrides) -> DeleteAction {
    let e = &graph.edges[edge];
    match overrides.get(&e.key(graph)) {
        Some(EdgeOverride::Delete) => DeleteAction::Delete,
        Some(EdgeOverride::SetNull) if e.nullable => DeleteAction::SetNull,
        _ => match e.on_delete {
            FkAction::SetNull => DeleteAction::SetNull,
            FkAction::SetDefault => DeleteAction::SetDefault,
            _ => DeleteAction::Delete,
        },
    }
}

/// How a cycle edge is neutralised before the deletes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Break {
    SetNull,
    Defer,
}

pub fn plan(graph: &FkGraph, overrides: &Overrides) -> PurgePlan {
    let n = graph.nodes.len();
    let actions: Vec<DeleteAction> = (0..graph.edges.len())
        .map(|i| effective_action(graph, i, overrides))
        .collect();

    // Tables that lose rows: reachable from the root through deleting edges.
    let mut deleted = vec![false; n];
    if n > 0 {
        deleted[FkGraph::ROOT] = true;
        let mut queue = VecDeque::from([FkGraph::ROOT]);
        while let Some(p) = queue.pop_front() {
            for (i, e) in graph.child_edges(p) {
                if actions[i] == DeleteAction::Delete && !deleted[e.child] {
                    deleted[e.child] = true;
                    queue.push_back(e.child);
                }
            }
        }
    }
    let active: Vec<bool> = graph
        .edges
        .iter()
        .enumerate()
        .map(|(i, e)| actions[i] == DeleteAction::Delete && deleted[e.parent])
        .collect();

    // Staging follows the deleting edges.
    let sccs = strongly_connected(graph, &deleted, |i| active[i]);
    let mut scc_of = vec![usize::MAX; n];
    for (s, members) in sccs.iter().enumerate() {
        for &m in members {
            scc_of[m] = s;
        }
    }
    let stages = stage_units(graph, &sccs, &scc_of, &active);

    // Deleting follows every foreign key between two tables that lose rows,
    // whatever its action: a detached edge still leaves the rows that are
    // deleted anyway pointing at deleted parents, and deleting the parent
    // first would fail (or let the database cascade behind our back).
    let ordering: Vec<bool> = graph
        .edges
        .iter()
        .map(|e| !e.is_self_reference() && deleted[e.parent] && deleted[e.child])
        .collect();
    let cycles = strongly_connected(graph, &deleted, |i| ordering[i]);
    let mut in_cycle = vec![false; n];
    for members in &cycles {
        if members.len() > 1 {
            for &m in members {
                in_cycle[m] = true;
            }
        }
    }

    // Break every cycle between tables: a nullable edge (UPDATE ... SET
    // NULL first), else a deferrable one (SET CONSTRAINTS ... DEFERRED).
    let mut warnings = Vec::new();
    let mut breaks: Vec<(usize, Break)> = Vec::new();
    let mut unresolved: BTreeSet<usize> = BTreeSet::new();
    for members in cycles.iter().filter(|m| m.len() > 1) {
        let inside: BTreeSet<usize> = members.iter().copied().collect();
        let mut remaining: BTreeSet<usize> = graph
            .edges
            .iter()
            .enumerate()
            .filter(|(i, e)| {
                ordering[*i] && inside.contains(&e.child) && inside.contains(&e.parent)
            })
            .map(|(i, _)| i)
            .collect();
        while let Some(cycle) = find_cycle(graph, &remaining) {
            let pick = cycle
                .iter()
                .copied()
                .find(|&i| {
                    let e = &graph.edges[i];
                    e.nullable && !graph.nodes[e.child].key.is_ctid()
                })
                .map(|i| (i, Break::SetNull))
                .or_else(|| {
                    cycle
                        .iter()
                        .copied()
                        .find(|&i| graph.edges[i].deferrable)
                        .map(|i| (i, Break::Defer))
                });
            match pick {
                Some((edge, how)) => {
                    breaks.push((edge, how));
                    remaining.remove(&edge);
                }
                None => {
                    warnings.push(unbreakable_cycle(graph, &cycle));
                    for i in &cycle {
                        remaining.remove(i);
                        unresolved.insert(*i);
                    }
                }
            }
        }
    }
    breaks.sort_unstable();

    let broken: BTreeSet<usize> = breaks.iter().map(|(e, _)| *e).collect();
    let order = delete_order(graph, &deleted, &ordering, &broken, &unresolved);

    let mut steps = Vec::new();
    for &(edge, how) in &breaks {
        if how == Break::Defer {
            steps.push(PurgeStep::Defer { edge });
        }
    }
    for &(edge, how) in &breaks {
        if how == Break::SetNull {
            steps.push(PurgeStep::Update {
                edge,
                reason: UpdateReason::CycleBreak,
            });
        }
    }
    for (i, e) in graph.edges.iter().enumerate() {
        if !deleted[e.parent] {
            continue;
        }
        let reason = match actions[i] {
            DeleteAction::Delete => continue,
            DeleteAction::SetDefault => UpdateReason::DbSetDefault,
            DeleteAction::SetNull if e.on_delete == FkAction::SetNull => UpdateReason::DbSetNull,
            DeleteAction::SetNull => UpdateReason::Detach,
        };
        steps.push(PurgeStep::Update { edge: i, reason });
    }
    steps.extend(order.into_iter().map(|node| PurgeStep::Delete { node }));

    let mut shared = vec![false; n];
    for (node, flag) in shared.iter_mut().enumerate() {
        let paths = graph
            .edges
            .iter()
            .filter(|e| e.child == node && !e.is_self_reference() && deleted[e.parent])
            .count();
        *flag = paths > 1;
    }

    let mut plan = PurgePlan {
        actions,
        deleted,
        in_cycle,
        shared,
        stages,
        steps,
        warnings,
    };
    plan.warnings.extend(structural_warnings(graph, &plan));
    plan.warnings.sort_by_key(|w| std::cmp::Reverse(w.severity));
    plan
}

/// Tarjan's strongly connected components over the deleted tables and the
/// edges accepted by `use_edge` (parent -> child, self-references ignored).
/// Components come out in index order.
fn strongly_connected(
    graph: &FkGraph,
    deleted: &[bool],
    use_edge: impl Fn(usize) -> bool,
) -> Vec<Vec<usize>> {
    struct State<'a> {
        adjacency: Vec<Vec<usize>>,
        index: Vec<Option<usize>>,
        low: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        next: usize,
        out: Vec<Vec<usize>>,
        _graph: &'a FkGraph,
    }
    fn visit(s: &mut State<'_>, v: usize) {
        s.index[v] = Some(s.next);
        s.low[v] = s.next;
        s.next += 1;
        s.stack.push(v);
        s.on_stack[v] = true;
        for k in 0..s.adjacency[v].len() {
            let w = s.adjacency[v][k];
            match s.index[w] {
                None => {
                    visit(s, w);
                    s.low[v] = s.low[v].min(s.low[w]);
                }
                Some(iw) if s.on_stack[w] => s.low[v] = s.low[v].min(iw),
                Some(_) => {}
            }
        }
        if Some(s.low[v]) == s.index[v] {
            let mut members = Vec::new();
            while let Some(w) = s.stack.pop() {
                s.on_stack[w] = false;
                members.push(w);
                if w == v {
                    break;
                }
            }
            members.sort_unstable();
            s.out.push(members);
        }
    }

    let n = graph.nodes.len();
    let mut adjacency = vec![Vec::new(); n];
    for (i, e) in graph.edges.iter().enumerate() {
        if use_edge(i) && !e.is_self_reference() {
            adjacency[e.parent].push(e.child);
        }
    }
    let mut state = State {
        adjacency,
        index: vec![None; n],
        low: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        next: 0,
        out: Vec::new(),
        _graph: graph,
    };
    for v in 0..n {
        if deleted[v] && state.index[v].is_none() {
            visit(&mut state, v);
        }
    }
    let mut out = state.out;
    out.sort_by_key(|m| m[0]);
    out
}

/// Staging units, parents first (Kahn's algorithm over the components;
/// ties broken by the smallest table index).
fn stage_units(
    graph: &FkGraph,
    sccs: &[Vec<usize>],
    scc_of: &[usize],
    active: &[bool],
) -> Vec<StageUnit> {
    let mut indegree = vec![0usize; sccs.len()];
    let mut successors = vec![BTreeSet::new(); sccs.len()];
    for (i, e) in graph.edges.iter().enumerate() {
        if active[i] {
            let (a, b) = (scc_of[e.parent], scc_of[e.child]);
            if a != b && successors[a].insert(b) {
                indegree[b] += 1;
            }
        }
    }
    let mut ready: BTreeSet<(usize, usize)> = (0..sccs.len())
        .filter(|&s| indegree[s] == 0)
        .map(|s| (sccs[s][0], s))
        .collect();
    let mut units = Vec::new();
    while let Some((_, s)) = ready.pop_first() {
        let members = &sccs[s];
        let unit = if members.len() > 1 {
            StageUnit::Loop(members.clone())
        } else {
            let node = members[0];
            let self_edges: Vec<usize> = graph
                .edges
                .iter()
                .enumerate()
                .filter(|(i, e)| active[*i] && e.child == node && e.parent == node)
                .map(|(i, _)| i)
                .collect();
            match self_edges.as_slice() {
                [] => StageUnit::Plain(node),
                [edge] => StageUnit::Recursive { node, edge: *edge },
                _ => StageUnit::Loop(vec![node]),
            }
        };
        units.push(unit);
        for &t in &successors[s] {
            indegree[t] -= 1;
            if indegree[t] == 0 {
                ready.insert((sccs[t][0], t));
            }
        }
    }
    units
}

/// A cycle (as edge indices, parent -> child) among `edges`, if any. The
/// first edge (by index) that closes a cycle is used, so the result is
/// deterministic.
fn find_cycle(graph: &FkGraph, edges: &BTreeSet<usize>) -> Option<Vec<usize>> {
    let mut out_edges: std::collections::BTreeMap<usize, Vec<usize>> = Default::default();
    for &i in edges {
        out_edges.entry(graph.edges[i].parent).or_default().push(i);
    }
    for &start in edges {
        let first = &graph.edges[start];
        // Path from first.child back to first.parent.
        let mut came_from: std::collections::BTreeMap<usize, usize> = Default::default();
        let mut queue = VecDeque::from([first.child]);
        let mut seen = BTreeSet::from([first.child]);
        while let Some(v) = queue.pop_front() {
            if v == first.parent {
                let mut cycle = vec![start];
                let mut at = v;
                while at != first.child {
                    let e = came_from[&at];
                    cycle.push(e);
                    at = graph.edges[e].parent;
                }
                return Some(cycle);
            }
            for &i in out_edges.get(&v).map(Vec::as_slice).unwrap_or_default() {
                let e = &graph.edges[i];
                if seen.insert(e.child) {
                    came_from.insert(e.child, i);
                    queue.push_back(e.child);
                }
            }
        }
    }
    None
}

fn unbreakable_cycle(graph: &FkGraph, cycle: &[usize]) -> SafetyWarning {
    let path = cycle
        .iter()
        .map(|&i| {
            let e = &graph.edges[i];
            format!("{} ({})", e.name, e.mapping(graph))
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut tables: Vec<String> = cycle
        .iter()
        .map(|&i| graph.nodes[graph.edges[i].child].display())
        .collect();
    tables.sort();
    tables.dedup();
    SafetyWarning::new(
        Severity::Blocker,
        format!(
            "Unbreakable foreign-key cycle between {}",
            tables.join(", ")
        ),
        format!(
            "These constraints form a cycle: {path}. Every one of them is NOT NULL (or \
             references a table without a key) and not DEFERRABLE, so the rows cannot be \
             deleted one table at a time. Make one constraint DEFERRABLE or nullable, or \
             detach one of these links."
        ),
    )
}

/// Delete order, leaf to root: a table is deleted once every table whose
/// rows reference it has been (Kahn's algorithm on the reversed graph).
/// Self-references, broken cycle edges and unresolved cycles don't order.
fn delete_order(
    graph: &FkGraph,
    deleted: &[bool],
    ordering: &[bool],
    broken: &BTreeSet<usize>,
    unresolved: &BTreeSet<usize>,
) -> Vec<usize> {
    let orders = |i: usize| ordering[i] && !broken.contains(&i) && !unresolved.contains(&i);
    let mut waiting = vec![0usize; graph.nodes.len()];
    for (i, e) in graph.edges.iter().enumerate() {
        if orders(i) {
            waiting[e.parent] += 1;
        }
    }
    // Deepest first, then by name: leaves before the tables they reference.
    let rank = |n: usize| {
        let node = &graph.nodes[n];
        (
            std::cmp::Reverse(node.depth),
            node.schema.clone(),
            node.name.clone(),
            n,
        )
    };
    let mut ready: BTreeSet<_> = (0..graph.nodes.len())
        .filter(|&n| deleted[n] && waiting[n] == 0)
        .map(rank)
        .collect();
    let mut order = Vec::new();
    let mut done = vec![false; graph.nodes.len()];
    while let Some((.., n)) = ready.pop_first() {
        order.push(n);
        done[n] = true;
        for (i, e) in graph.edges.iter().enumerate() {
            if orders(i) && e.child == n {
                waiting[e.parent] -= 1;
                if waiting[e.parent] == 0 && !done[e.parent] {
                    ready.insert(rank(e.parent));
                }
            }
        }
    }
    // Only an unbreakable cycle (reported as a blocker) leaves tables here.
    let mut rest: Vec<_> = (0..graph.nodes.len())
        .filter(|&n| deleted[n] && !done[n])
        .map(rank)
        .collect();
    rest.sort();
    order.extend(rest.into_iter().map(|(.., n)| n));
    order
}

fn structural_warnings(graph: &FkGraph, plan: &PurgePlan) -> Vec<SafetyWarning> {
    let mut out = Vec::new();
    let list = |items: Vec<String>| {
        items
            .into_iter()
            .map(|s| format!("• {s}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let unindexed: Vec<String> = graph
        .edges
        .iter()
        .enumerate()
        .filter(|(i, e)| plan.affected_edge(graph, *i) && !e.indexed)
        .map(|(_, e)| {
            format!(
                "{} ({}) for {}",
                graph.nodes[e.child].display(),
                e.child_columns.join(", "),
                e.name
            )
        })
        .collect();
    if !unindexed.is_empty() {
        out.push(SafetyWarning::new(
            Severity::Warning,
            format!("{} foreign key(s) without an index", unindexed.len()),
            format!(
                "Finding (and checking) the referencing rows scans these tables, which is \
                 slow on large tables and holds locks longer:\n{}",
                list(unindexed)
            ),
        ));
    }

    let mut triggers = Vec::new();
    for (n, node) in graph.nodes.iter().enumerate() {
        if plan.deleted[n] && !node.delete_triggers.is_empty() {
            triggers.push(format!(
                "{} ON DELETE: {}",
                node.display(),
                node.delete_triggers.join(", ")
            ));
        }
    }
    let mut updated: Vec<usize> = plan
        .steps
        .iter()
        .filter_map(|s| match s {
            PurgeStep::Update { edge, .. } => Some(graph.edges[*edge].child),
            _ => None,
        })
        .collect();
    updated.sort_unstable();
    updated.dedup();
    for n in &updated {
        let node = &graph.nodes[*n];
        if !node.update_triggers.is_empty() {
            triggers.push(format!(
                "{} ON UPDATE: {}",
                node.display(),
                node.update_triggers.join(", ")
            ));
        }
    }
    if !triggers.is_empty() {
        out.push(SafetyWarning::new(
            Severity::Warning,
            "Triggers will fire",
            format!(
                "These user triggers run for every affected row and may have side effects \
                 (audit rows, notifications, other deletes) that the preview cannot show:\n{}",
                list(triggers)
            ),
        ));
    }

    let ctid: Vec<String> = graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(n, node)| plan.deleted[*n] && node.key.is_ctid())
        .map(|(_, node)| node.display())
        .collect();
    if !ctid.is_empty() {
        out.push(SafetyWarning::new(
            Severity::Warning,
            "Tables without a primary key",
            format!(
                "Rows of these tables are identified by their physical address (ctid), which \
                 is only valid inside one transaction. Run the purge from this tool; don't \
                 save the script and run it later:\n{}",
                list(ctid)
            ),
        ));
    }

    let unique: Vec<String> = graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(n, node)| plan.deleted[*n] && matches!(node.key, RowKey::Unique { .. }))
        .map(|(_, node)| format!("{}: {}", node.display(), node.key.describe()))
        .collect();
    if !unique.is_empty() {
        out.push(SafetyWarning::new(
            Severity::Info,
            "Rows identified by a unique index",
            format!(
                "These tables have no primary key; a unique index over NOT NULL columns \
                 identifies their rows instead:\n{}",
                list(unique)
            ),
        ));
    }

    let rls: Vec<String> = graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(n, node)| (plan.deleted[*n] || updated.contains(n)) && node.row_security)
        .map(|(_, node)| node.display())
        .collect();
    if !rls.is_empty() {
        out.push(SafetyWarning::new(
            Severity::Warning,
            "Row-level security is enabled",
            format!(
                "The preview only sees rows your role may see. Rows hidden by a policy are \
                 not counted, and still block the delete if they reference deleted rows:\n{}",
                list(rls)
            ),
        ));
    }

    let deferred: Vec<String> = plan
        .steps
        .iter()
        .filter_map(|s| match s {
            PurgeStep::Defer { edge } => Some(graph.edges[*edge].qualified_name(graph)),
            _ => None,
        })
        .collect();
    if !deferred.is_empty() {
        out.push(SafetyWarning::new(
            Severity::Info,
            "Constraints deferred to break a cycle",
            format!(
                "SET CONSTRAINTS ... DEFERRED is used for: {}. They are checked at COMMIT \
                 (and at the end of a dry run).",
                deferred.join(", ")
            ),
        ));
    }

    let set_default: Vec<String> = plan
        .steps
        .iter()
        .filter_map(|s| match s {
            PurgeStep::Update {
                edge,
                reason: UpdateReason::DbSetDefault,
            } => Some(graph.edges[*edge].name.clone()),
            _ => None,
        })
        .collect();
    if !set_default.is_empty() {
        out.push(SafetyWarning::new(
            Severity::Info,
            "ON DELETE SET DEFAULT",
            format!(
                "The referencing columns are reset to their defaults, which must reference \
                 rows that still exist: {}",
                set_default.join(", ")
            ),
        ));
    }

    out.push(SafetyWarning::new(
        Severity::Info,
        "Only declared foreign keys are followed",
        "PostgreSQL only knows about declared foreign keys. Soft references (ids stored \
         without a constraint, polymorphic `entity_type`/`entity_id` pairs, links kept by \
         the application or in other databases) are not detected.",
    ));
    out
}

/// Warnings that depend on the previewed counts.
pub fn impact_warnings(
    graph: &FkGraph,
    impact: &Impact,
    large_threshold: u64,
    root_truncated: bool,
    root_limit: usize,
) -> Vec<SafetyWarning> {
    let mut out = Vec::new();
    let total = impact.total_deleted();
    if total > large_threshold {
        out.push(SafetyWarning::new(
            Severity::Warning,
            format!("Large deletion: {total} rows"),
            format!(
                "{total} rows in {} table(s) will be deleted (threshold {large_threshold}). \
                 Consider purging in smaller batches with a tighter filter or row limit.",
                impact.deleted.iter().filter(|&&c| c > 0).count()
            ),
        ));
    }
    if root_truncated {
        out.push(SafetyWarning::new(
            Severity::Warning,
            format!("Row limit reached ({root_limit} rows)"),
            format!(
                "More rows of {} match the filter. Only the first {root_limit} (by key) were \
                 scanned and will be purged; run the purge again for the rest.",
                graph.root().display()
            ),
        ));
    }
    out
}

// ---- SQL building blocks -------------------------------------------------------

/// `pg_temp."_purge_<n>_<table>"`, within PostgreSQL's identifier limit.
pub fn staging_table(graph: &FkGraph, node: usize) -> String {
    let prefix = format!("_purge_{node}_");
    let name = &graph.nodes[node].name;
    let mut end = name
        .len()
        .min(MAX_IDENTIFIER_BYTES.saturating_sub(prefix.len()));
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "pg_temp.{}",
        quote_ident(&format!("{prefix}{}", &name[..end]))
    )
}

fn cols(alias: &str, names: &[String]) -> Vec<String> {
    names
        .iter()
        .map(|c| format!("{alias}.{}", quote_ident(c)))
        .collect()
}

fn plain(names: &[String]) -> String {
    names
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `a.x = b.y AND ...` pairwise.
fn equal(left: &[String], right: &[String]) -> String {
    left.iter()
        .zip(right)
        .map(|(l, r)| format!("{l} = {r}"))
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// Live key of `alias` matches staged key of `staged_alias`.
fn key_match(graph: &FkGraph, node: usize, alias: &str, staged_alias: &str) -> String {
    let key = &graph.nodes[node].key;
    equal(
        &cols(alias, &key.live_names()),
        &cols(staged_alias, &key.staged_names()),
    )
}

/// How rows of the child (alias `child_alias`) are linked to staged parent
/// rows in `source` (alias `p`).
struct Link {
    /// `Some(parent table)` when the FK references columns other than the
    /// parent's key: the parent table is joined as `pp`.
    via_parent: Option<String>,
    /// `pp.key = p.key` (only with `via_parent`).
    parent_to_staged: String,
    source: String,
    /// The FK condition: `c.fk = p.col` or `c.fk = pp.col`.
    on: String,
}

impl Link {
    fn new(graph: &FkGraph, edge: &FkEdge, child_alias: &str, source: &str) -> Self {
        let parent = &graph.nodes[edge.parent];
        let key_names = parent.key.live_names();
        let direct = !parent.key.is_ctid()
            && edge.parent_columns.len() == key_names.len()
            && edge.parent_columns.iter().all(|c| key_names.contains(c));
        let child_cols = cols(child_alias, &edge.child_columns);
        if direct {
            Self {
                via_parent: None,
                parent_to_staged: String::new(),
                source: source.to_owned(),
                on: equal(&child_cols, &cols("p", &edge.parent_columns)),
            }
        } else {
            Self {
                via_parent: Some(parent.qualified()),
                parent_to_staged: key_match(graph, edge.parent, "pp", "p"),
                source: source.to_owned(),
                on: equal(&child_cols, &cols("pp", &edge.parent_columns)),
            }
        }
    }

    /// Joins after `FROM child AS c`.
    fn joins(&self) -> String {
        match &self.via_parent {
            None => format!("JOIN {} AS p ON {}", self.source, self.on),
            Some(parent) => format!(
                "JOIN {parent} AS pp ON {}\n    JOIN {} AS p ON {}",
                self.on, self.source, self.parent_to_staged
            ),
        }
    }

    /// `FROM` items for `UPDATE ... FROM` / `EXISTS (SELECT 1 FROM ...)`.
    fn using_items(&self) -> String {
        match &self.via_parent {
            None => format!("{} AS p", self.source),
            Some(parent) => format!(
                "{parent} AS pp JOIN {} AS p ON {}",
                self.source, self.parent_to_staged
            ),
        }
    }
}

/// `SELECT c.<key> FROM child AS c JOIN ...` for one edge into `edge.child`.
fn select_via(graph: &FkGraph, edge: usize, source: &str, distinct: bool) -> String {
    let e = &graph.edges[edge];
    let child = &graph.nodes[e.child];
    let link = Link::new(graph, e, "c", source);
    format!(
        "SELECT {}{}\n    FROM {} AS c\n    {}",
        if distinct { "DISTINCT " } else { "" },
        cols("c", &child.key.live_names()).join(", "),
        child.qualified(),
        link.joins()
    )
}

fn edge_comment(graph: &FkGraph, edge: usize) -> String {
    let e = &graph.edges[edge];
    let mut s = format!("{}: {}", e.name, e.mapping(graph));
    if let Some(badge) = e.on_delete.badge() {
        let _ = write!(s, " [{badge}]");
    }
    s
}

/// One SQL statement of a purge, with a comment and its role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptStatement {
    pub kind: StatementKind,
    pub comment: String,
    /// Without the trailing `;`.
    pub sql: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementKind {
    CreateStaging,
    Seed,
    Stage,
    /// An entry of [`PurgePlan::steps`] (index).
    Step(usize),
}

/// Where the root rows come from.
#[derive(Debug, Clone, Copy)]
pub enum Seed<'a> {
    /// The reviewed keys, as literals.
    Keys(&'a [RootKey]),
    /// The user's filter (preview scans only), first `limit + 1` rows by key.
    Filter { filter: &'a str, limit: usize },
}

fn create_staging(graph: &FkGraph, node: usize) -> ScriptStatement {
    let key = &graph.nodes[node].key;
    let columns = key
        .staged_names()
        .iter()
        .zip(key.staged_types())
        .map(|(n, t)| format!("{} {t}", quote_ident(n)))
        .collect::<Vec<_>>()
        .join(", ");
    ScriptStatement {
        kind: StatementKind::CreateStaging,
        comment: format!("keys of {} rows to delete", graph.nodes[node].display()),
        sql: format!(
            "CREATE TEMP TABLE {} ({columns}, PRIMARY KEY ({})) ON COMMIT DROP",
            staging_table(graph, node),
            plain(&key.staged_names())
        ),
    }
}

fn seed_statements(graph: &FkGraph, seed: Seed<'_>) -> Vec<ScriptStatement> {
    let root = graph.root();
    let target = staging_table(graph, FkGraph::ROOT);
    let staged = plain(&root.key.staged_names());
    match seed {
        Seed::Keys(keys) => keys
            .chunks(SEED_CHUNK)
            .enumerate()
            .map(|(i, chunk)| {
                let rows = chunk
                    .iter()
                    .map(|k| {
                        let values: Vec<String> = k.iter().map(|v| quote_literal(v)).collect();
                        format!("    ({})", values.join(", "))
                    })
                    .collect::<Vec<_>>()
                    .join(",\n");
                let first = i * SEED_CHUNK + 1;
                ScriptStatement {
                    kind: StatementKind::Seed,
                    comment: format!(
                        "root rows {first}-{} of {} (the rows reviewed in the preview)",
                        first + chunk.len() - 1,
                        keys.len()
                    ),
                    sql: format!("INSERT INTO {target} ({staged}) VALUES\n{rows}"),
                }
            })
            .collect(),
        Seed::Filter { filter, limit } => {
            let live = plain(&root.key.live_names());
            vec![ScriptStatement {
                kind: StatementKind::Seed,
                comment: format!("root rows matching the filter (first {limit} by key)"),
                sql: format!(
                    "INSERT INTO {target} ({staged})\nSELECT {live}\nFROM {}\nWHERE (\n{}\n)\nORDER BY {live}\nLIMIT {}",
                    root.qualified(),
                    filter.trim(),
                    limit + 1
                ),
            }]
        }
    }
}

/// Fill one plain table: the `UNION` of its rows reached through each
/// deleting edge from an already staged parent.
fn stage_from_parents(graph: &FkGraph, node: usize, edges: &[usize]) -> ScriptStatement {
    let target = staging_table(graph, node);
    let staged = plain(&graph.nodes[node].key.staged_names());
    let parts: Vec<String> = edges
        .iter()
        .map(|&i| {
            format!(
                "    -- {}\n    {}",
                edge_comment(graph, i),
                select_via(
                    graph,
                    i,
                    &staging_table(graph, graph.edges[i].parent),
                    edges.len() == 1
                )
            )
        })
        .collect();
    ScriptStatement {
        kind: StatementKind::Stage,
        comment: format!(
            "{} rows referencing rows being deleted{}",
            graph.nodes[node].display(),
            if edges.len() > 1 {
                " (UNION removes rows reached through several foreign keys)"
            } else {
                ""
            }
        ),
        sql: format!(
            "INSERT INTO {target} ({staged})\n{}",
            parts.join("\n    UNION\n")
        ),
    }
}

/// Expand a table's staged rows along its self-reference.
fn stage_recursive(graph: &FkGraph, node: usize, edge: usize) -> ScriptStatement {
    let target = staging_table(graph, node);
    let key = &graph.nodes[node].key;
    let staged = plain(&key.staged_names());
    let e = &graph.edges[edge];
    let link = Link::new(graph, e, "c", "r");
    ScriptStatement {
        kind: StatementKind::Stage,
        comment: format!(
            "{} rows below them through the self-reference {} (UNION stops at cycles)",
            graph.nodes[node].display(),
            edge_comment(graph, edge)
        ),
        sql: format!(
            "WITH RECURSIVE r ({staged}) AS (\n        SELECT {staged} FROM {target}\n    UNION\n        SELECT {}\n        FROM {} AS c\n        {}\n)\nINSERT INTO {target} ({staged})\nSELECT {}\nFROM r\nWHERE NOT EXISTS (SELECT 1 FROM {target} AS x WHERE {})",
            cols("c", &key.live_names()).join(", "),
            graph.nodes[node].qualified(),
            link.joins().replace('\n', "\n    "),
            cols("r", &key.staged_names()).join(", "),
            equal(
                &cols("x", &key.staged_names()),
                &cols("r", &key.staged_names())
            )
        ),
    }
}

/// Fixed-point loop over the edges inside a foreign-key cycle.
fn stage_loop(graph: &FkGraph, members: &[usize], edges: &[usize]) -> ScriptStatement {
    let mut body = String::new();
    for &i in edges {
        let e = &graph.edges[i];
        let child = &graph.nodes[e.child];
        let target = staging_table(graph, e.child);
        let staged_names = child.key.staged_names();
        let link = Link::new(graph, e, "c", &staging_table(graph, e.parent));
        let _ = write!(
            body,
            "        -- {}\n        INSERT INTO {target} ({})\n        SELECT DISTINCT {}\n        FROM {} AS c\n        {}\n        WHERE NOT EXISTS (SELECT 1 FROM {target} AS x WHERE {});\n        GET DIAGNOSTICS _purge_added = ROW_COUNT;\n        _purge_total := _purge_total + _purge_added;\n",
            edge_comment(graph, i),
            plain(&staged_names),
            cols("c", &child.key.live_names()).join(", "),
            child.qualified(),
            link.joins().replace('\n', "\n        "),
            key_match(graph, e.child, "c", "x"),
        );
    }
    let mut tag = "$purge$".to_owned();
    let mut n = 1;
    while body.contains(&tag) {
        tag = format!("$purge{n}$");
        n += 1;
    }
    let names: Vec<String> = members.iter().map(|&m| graph.nodes[m].display()).collect();
    ScriptStatement {
        kind: StatementKind::Stage,
        comment: format!(
            "{}: foreign-key cycle, repeated until no new rows are found",
            names.join(", ")
        ),
        sql: format!(
            "DO {tag}\nDECLARE\n    _purge_added bigint;\n    _purge_total bigint;\nBEGIN\n    LOOP\n        _purge_total := 0;\n{body}        EXIT WHEN _purge_total = 0;\n    END LOOP;\nEND\n{tag}"
        ),
    }
}

/// Upward closure: the tables that must be staged to stage `targets`.
fn with_ancestors(graph: &FkGraph, plan: &PurgePlan, targets: &[usize]) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    let mut queue: VecDeque<usize> = targets
        .iter()
        .copied()
        .filter(|&n| plan.deleted[n])
        .collect();
    while let Some(n) = queue.pop_front() {
        if !out.insert(n) {
            continue;
        }
        for (i, e) in graph.parent_edges(n) {
            if plan.actions[i] == DeleteAction::Delete && plan.deleted[e.parent] {
                queue.push_back(e.parent);
            }
        }
    }
    out
}

/// Tables to stage before previewing `node`'s affected rows.
pub fn stage_closure(graph: &FkGraph, plan: &PurgePlan, node: usize) -> BTreeSet<usize> {
    let mut targets = vec![node];
    for step in &plan.steps {
        if let PurgeStep::Update { edge, .. } = step
            && graph.edges[*edge].child == node
        {
            targets.push(graph.edges[*edge].parent);
        }
    }
    with_ancestors(graph, plan, &targets)
}

/// Create, seed and fill the staging tables (all, or just `only`).
pub fn staging_statements(
    graph: &FkGraph,
    plan: &PurgePlan,
    seed: Seed<'_>,
    only: Option<&BTreeSet<usize>>,
) -> Vec<ScriptStatement> {
    let wanted = |n: usize| plan.deleted[n] && only.is_none_or(|o| o.contains(&n));
    let mut out: Vec<ScriptStatement> = (0..graph.nodes.len())
        .filter(|&n| wanted(n))
        .map(|n| create_staging(graph, n))
        .collect();
    if graph.nodes.is_empty() || !wanted(FkGraph::ROOT) {
        return out;
    }
    out.extend(seed_statements(graph, seed));

    let active =
        |i: usize| plan.actions[i] == DeleteAction::Delete && plan.deleted[graph.edges[i].parent];
    for unit in &plan.stages {
        match unit {
            StageUnit::Plain(n) | StageUnit::Recursive { node: n, .. } if !wanted(*n) => {}
            StageUnit::Plain(n) | StageUnit::Recursive { node: n, .. } => {
                let entry: Vec<usize> = graph
                    .parent_edges(*n)
                    .filter(|(i, e)| active(*i) && !e.is_self_reference())
                    .map(|(i, _)| i)
                    .collect();
                if !entry.is_empty() {
                    out.push(stage_from_parents(graph, *n, &entry));
                }
                if let StageUnit::Recursive { edge, .. } = unit {
                    out.push(stage_recursive(graph, *n, *edge));
                }
            }
            StageUnit::Loop(members) => {
                if !members.iter().all(|&m| wanted(m)) {
                    continue;
                }
                let inside = |n: usize| members.contains(&n);
                for &m in members {
                    let entry: Vec<usize> = graph
                        .parent_edges(m)
                        .filter(|(i, e)| active(*i) && !inside(e.parent))
                        .map(|(i, _)| i)
                        .collect();
                    if !entry.is_empty() {
                        out.push(stage_from_parents(graph, m, &entry));
                    }
                }
                let internal: Vec<usize> = graph
                    .edges
                    .iter()
                    .enumerate()
                    .filter(|(i, e)| active(*i) && inside(e.child) && inside(e.parent))
                    .map(|(i, _)| i)
                    .collect();
                out.push(stage_loop(graph, members, &internal));
            }
        }
    }
    out
}

/// The pieces of an `UPDATE` step: target, `SET` list, `FROM` items and
/// condition (shared by the statement and its preview count / rows).
struct UpdateParts {
    target: String,
    set: String,
    from: String,
    condition: String,
}

fn update_parts(
    graph: &FkGraph,
    plan: &PurgePlan,
    edge: usize,
    reason: UpdateReason,
) -> UpdateParts {
    let e = &graph.edges[edge];
    let child = e.child;
    let link = Link::new(graph, e, "c", &staging_table(graph, e.parent));
    let (columns, value) = match reason {
        UpdateReason::CycleBreak => (e.child_columns.as_slice(), "NULL"),
        UpdateReason::DbSetDefault => (e.columns_to_set(DeleteAction::SetDefault), "DEFAULT"),
        UpdateReason::DbSetNull | UpdateReason::Detach => {
            (e.columns_to_set(DeleteAction::SetNull), "NULL")
        }
    };
    let set = columns
        .iter()
        .map(|c| format!("{} = {value}", quote_ident(c)))
        .collect::<Vec<_>>()
        .join(", ");
    let staged_child = staging_table(graph, child);
    let (from, condition) = if reason == UpdateReason::CycleBreak {
        (
            format!("{staged_child} AS x, {}", link.using_items()),
            format!("{} AND {}", key_match(graph, child, "c", "x"), link.on),
        )
    } else if plan.deleted[child] {
        (
            link.using_items(),
            format!(
                "{}\n  AND NOT EXISTS (SELECT 1 FROM {staged_child} AS x WHERE {})",
                link.on,
                key_match(graph, child, "c", "x")
            ),
        )
    } else {
        (link.using_items(), link.on.clone())
    };
    UpdateParts {
        target: graph.nodes[child].qualified(),
        set,
        from,
        condition,
    }
}

fn reason_text(reason: UpdateReason) -> &'static str {
    match reason {
        UpdateReason::Detach => "detach (chosen in the preview)",
        UpdateReason::DbSetNull => "ON DELETE SET NULL, done explicitly",
        UpdateReason::DbSetDefault => "ON DELETE SET DEFAULT, done explicitly",
        UpdateReason::CycleBreak => "break the foreign-key cycle before deleting",
    }
}

/// Label of a step for lists and dry-run results.
pub fn step_label(graph: &FkGraph, plan: &PurgePlan, step: usize) -> String {
    match plan.steps[step] {
        PurgeStep::Defer { edge } => format!(
            "SET CONSTRAINTS {} DEFERRED",
            graph.edges[edge].qualified_name(graph)
        ),
        PurgeStep::Update { edge, reason } => {
            let e = &graph.edges[edge];
            let what = match reason {
                UpdateReason::DbSetDefault => "SET DEFAULT",
                _ => "SET NULL",
            };
            format!(
                "UPDATE {} {what} ({}) via {}",
                graph.nodes[e.child].display(),
                e.columns_to_set(plan.actions[edge]).join(", "),
                e.name
            )
        }
        PurgeStep::Delete { node } => format!("DELETE {}", graph.nodes[node].display()),
    }
}

/// The defer / update / delete statements, in execution order.
pub fn step_statements(graph: &FkGraph, plan: &PurgePlan) -> Vec<ScriptStatement> {
    plan.steps
        .iter()
        .enumerate()
        .map(|(i, step)| {
            let kind = StatementKind::Step(i);
            match *step {
                PurgeStep::Defer { edge } => ScriptStatement {
                    kind,
                    comment: format!(
                        "check {} at COMMIT instead of per statement (breaks a cycle)",
                        edge_comment(graph, edge)
                    ),
                    sql: format!(
                        "SET CONSTRAINTS {} DEFERRED",
                        graph.edges[edge].qualified_name(graph)
                    ),
                },
                PurgeStep::Update { edge, reason } => {
                    let parts = update_parts(graph, plan, edge, reason);
                    ScriptStatement {
                        kind,
                        comment: format!("{}: {}", reason_text(reason), edge_comment(graph, edge)),
                        sql: format!(
                            "UPDATE {} AS c\nSET {}\nFROM {}\nWHERE {}",
                            parts.target, parts.set, parts.from, parts.condition
                        ),
                    }
                }
                PurgeStep::Delete { node } => {
                    let incoming: Vec<String> = graph
                        .parent_edges(node)
                        .filter(|(e, _)| plan.affected_edge(graph, *e))
                        .filter_map(|(_, e)| e.on_delete.badge())
                        .map(str::to_owned)
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    let root = if node == FkGraph::ROOT { " (root)" } else { "" };
                    let badges = if incoming.is_empty() {
                        String::new()
                    } else {
                        format!(" [{}]", incoming.join(", "))
                    };
                    ScriptStatement {
                        kind,
                        comment: format!("delete {}{root}{badges}", graph.nodes[node].display()),
                        sql: format!(
                            "DELETE FROM {} AS t\nUSING {} AS p\nWHERE {}",
                            graph.nodes[node].qualified(),
                            staging_table(graph, node),
                            key_match(graph, node, "t", "p")
                        ),
                    }
                }
            }
        })
        .collect()
}

/// Everything shown at the top of the script.
#[derive(Debug, Clone, Default)]
pub struct ScriptHeader {
    pub database: String,
    pub filter: String,
    pub impact: Option<Impact>,
}

/// A complete purge: staging (seeded with the reviewed keys) and steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeScript {
    pub statements: Vec<ScriptStatement>,
}

pub fn script(graph: &FkGraph, plan: &PurgePlan, keys: &[RootKey]) -> PurgeScript {
    let mut statements = staging_statements(graph, plan, Seed::Keys(keys), None);
    statements.extend(step_statements(graph, plan));
    PurgeScript { statements }
}

impl PurgeScript {
    /// The script as text: header, `BEGIN;`, statements, `COMMIT;`.
    pub fn render(
        &self,
        graph: &FkGraph,
        plan: &PurgePlan,
        keys: &[RootKey],
        header: &ScriptHeader,
    ) -> String {
        let mut s = String::new();
        let root = graph.root();
        let _ = writeln!(
            s,
            "-- Cascade delete (dependency purge) generated by PG Workbench"
        );
        if !header.database.is_empty() {
            let _ = writeln!(s, "-- Database: {}", header.database);
        }
        let _ = writeln!(
            s,
            "-- Root table: {} ({} row(s), identified by {})",
            root.display(),
            keys.len(),
            root.key.describe()
        );
        if !header.filter.trim().is_empty() {
            let _ = writeln!(s, "-- Filter used for the preview:");
            for line in header.filter.trim().lines() {
                let _ = writeln!(s, "--   {line}");
            }
        }
        if let Some(impact) = &header.impact {
            let _ = writeln!(
                s,
                "-- Previewed: {} row(s) deleted, {} row(s) updated, in {} table(s)",
                impact.total_deleted(),
                impact.total_updated(),
                impact.tables_affected(graph, plan)
            );
        }
        let _ = writeln!(s, "--\n-- Execution order:");
        for i in 0..plan.steps.len() {
            let count = header
                .impact
                .as_ref()
                .and_then(|imp| imp.step_rows(plan, i));
            let _ = write!(s, "--   {:>2}. {}", i + 1, step_label(graph, plan, i));
            if let Some(c) = count {
                let _ = write!(s, "  ({c} row(s) previewed)");
            }
            s.push('\n');
        }
        let _ = writeln!(
            s,
            "--\n-- The root rows are pinned by key: rows matching the filter later are not\n\
             -- touched. Dependent rows are found again inside this transaction, so rows\n\
             -- added since the preview are included (a dry run shows the current counts).\n\
             -- Staging tables are temporary and dropped at COMMIT or ROLLBACK."
        );
        if plan
            .deleted
            .iter()
            .zip(&graph.nodes)
            .any(|(d, n)| *d && n.key.is_ctid())
        {
            let _ = writeln!(
                s,
                "--\n-- WARNING: some tables have no primary key; their rows are identified by\n\
                 -- ctid, which changes when rows are updated or moved. Run this script only\n\
                 -- right away, never later or on another server."
            );
        }
        for w in plan
            .warnings
            .iter()
            .filter(|w| w.severity == Severity::Blocker)
        {
            let _ = writeln!(s, "--\n-- BLOCKER: {}", w.title);
        }
        s.push_str("\nBEGIN;\n");
        for st in &self.statements {
            s.push('\n');
            for line in st.comment.lines() {
                let _ = writeln!(s, "-- {line}");
            }
            let _ = writeln!(s, "{};", st.sql);
        }
        s.push_str("\nCOMMIT;\n");
        s
    }
}

// ---- preview queries -------------------------------------------------------------

/// Number of staged rows of `node`.
pub fn staged_count_sql(graph: &FkGraph, node: usize) -> String {
    format!("SELECT count(*) FROM {}", staging_table(graph, node))
}

/// Rows an `UPDATE` step would change.
pub fn update_count_sql(
    graph: &FkGraph,
    plan: &PurgePlan,
    edge: usize,
    reason: UpdateReason,
) -> String {
    let p = update_parts(graph, plan, edge, reason);
    format!(
        "SELECT count(*) FROM {} AS c\nWHERE EXISTS (SELECT 1 FROM {} WHERE {})",
        p.target, p.from, p.condition
    )
}

/// The root keys staged by a filter seed, as text, in key order.
pub fn root_keys_sql(graph: &FkGraph) -> String {
    let staged = graph.root().key.staged_names();
    let as_text: Vec<String> = cols("k", &staged)
        .into_iter()
        .map(|c| format!("{c}::text"))
        .collect();
    format!(
        "SELECT {} FROM {} AS k ORDER BY {}",
        as_text.join(", "),
        staging_table(graph, FkGraph::ROOT),
        cols("k", &staged).join(", ")
    )
}

/// Drop the last staged root row (the one past the row limit).
pub fn trim_root_sql(graph: &FkGraph) -> String {
    let staged = graph.root().key.staged_names();
    let table = staging_table(graph, FkGraph::ROOT);
    format!(
        "DELETE FROM {table} AS k USING (SELECT {} FROM {table} ORDER BY {} DESC LIMIT 1) AS l WHERE {}",
        plain(&staged),
        staged
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(" DESC, "),
        equal(&cols("k", &staged), &cols("l", &staged))
    )
}

/// Leading columns of a rows query before the table's own columns.
pub const ROWS_ACTION_COLUMN: &str = "purge action";

/// Rows of `node` that the purge deletes or updates, one page.
///
/// Columns: the action, the key as text (one column per key column), the
/// key again (typed, for sorting), then `t.*`. `selection_only` returns
/// just the staged rows (the root's scanned rows, for row selection).
pub fn rows_sql(
    graph: &FkGraph,
    plan: &PurgePlan,
    node: usize,
    selection_only: bool,
    page: Option<(usize, usize)>,
) -> String {
    let key = &graph.nodes[node].key;
    let live = key.live_names();
    let lead = |alias: &str, action: &str| {
        let mut parts = vec![format!(
            "{}::text AS {}",
            quote_literal(action),
            quote_ident(ROWS_ACTION_COLUMN)
        )];
        for (i, c) in cols(alias, &live).iter().enumerate() {
            parts.push(format!(
                "{c}::text AS {}",
                quote_ident(&format!("purge key {}", i + 1))
            ));
        }
        for (i, c) in cols(alias, &live).iter().enumerate() {
            parts.push(format!(
                "{c} AS {}",
                quote_ident(&format!("purge sort {}", i + 1))
            ));
        }
        parts.push(format!("{alias}.*"));
        parts.join(", ")
    };
    let table = graph.nodes[node].qualified();
    let mut branches = Vec::new();
    if plan.deleted[node] {
        branches.push(format!(
            "SELECT {}\n    FROM {table} AS t\n    JOIN {} AS p ON {}",
            lead("t", if selection_only { "selected" } else { "delete" }),
            staging_table(graph, node),
            key_match(graph, node, "t", "p")
        ));
    }
    if !selection_only {
        for step in &plan.steps {
            if let PurgeStep::Update { edge, reason } = *step
                && graph.edges[edge].child == node
                && reason != UpdateReason::CycleBreak
            {
                let p = update_parts(graph, plan, edge, reason);
                let what = if reason == UpdateReason::DbSetDefault {
                    "set default"
                } else {
                    "set null"
                };
                branches.push(format!(
                    "SELECT {}\n    FROM {table} AS c\n    WHERE EXISTS (SELECT 1 FROM {} WHERE {})",
                    lead("c", &format!("{what}: {}", graph.edges[edge].name)),
                    p.from,
                    p.condition
                ));
            }
        }
    }
    if branches.is_empty() {
        // Nothing happens to this table; keep the shape of the result.
        branches.push(format!(
            "SELECT {}\n    FROM {table} AS t\n    WHERE false",
            lead("t", "none")
        ));
    }
    let order: Vec<String> = (1..=live.len())
        .map(|i| format!("q.{}", quote_ident(&format!("purge sort {i}"))))
        .chain([format!("q.{}", quote_ident(ROWS_ACTION_COLUMN))])
        .collect();
    let mut sql = format!(
        "SELECT q.* FROM (\n    {}\n) AS q\nORDER BY {}",
        branches.join("\n  UNION ALL\n    "),
        order.join(", ")
    );
    if let Some((offset, limit)) = page {
        let _ = write!(sql, "\nLIMIT {limit} OFFSET {offset}");
    }
    sql
}

/// Tag of a deleted row in [`restore_rows_sql`]; updated rows are tagged
/// `u<edge>`.
pub const RESTORE_DELETED_TAG: &str = "d";

/// The affected rows of `node` for a restore script: a tag
/// ([`RESTORE_DELETED_TAG`] for deleted rows, `u<edge>` for rows an
/// `UPDATE` step changes), then every column in `columns` as text, ordered
/// by key. Runs in a filled preview transaction.
pub fn restore_rows_sql(
    graph: &FkGraph,
    plan: &PurgePlan,
    node: usize,
    columns: &[String],
) -> String {
    let live = graph.nodes[node].key.live_names();
    let select = |alias: &str, tag: &str| {
        let mut parts = vec![format!("{}::text AS purge_tag", quote_literal(tag))];
        for (i, c) in cols(alias, columns).iter().enumerate() {
            parts.push(format!("{c}::text AS c{i}"));
        }
        for (i, c) in cols(alias, &live).iter().enumerate() {
            parts.push(format!("{c} AS s{i}"));
        }
        parts.join(", ")
    };
    let table = graph.nodes[node].qualified();
    let mut branches = Vec::new();
    if plan.deleted[node] {
        branches.push(format!(
            "SELECT {}\n    FROM {table} AS t\n    JOIN {} AS p ON {}",
            select("t", RESTORE_DELETED_TAG),
            staging_table(graph, node),
            key_match(graph, node, "t", "p")
        ));
    }
    for step in &plan.steps {
        if let PurgeStep::Update { edge, reason } = *step
            && graph.edges[edge].child == node
            && reason != UpdateReason::CycleBreak
        {
            let p = update_parts(graph, plan, edge, reason);
            branches.push(format!(
                "SELECT {}\n    FROM {table} AS c\n    WHERE EXISTS (SELECT 1 FROM {} WHERE {})",
                select("c", &format!("u{edge}")),
                p.from,
                p.condition
            ));
        }
    }
    if branches.is_empty() {
        branches.push(format!(
            "SELECT {}\n    FROM {table} AS t\n    WHERE false",
            select("t", RESTORE_DELETED_TAG)
        ));
    }
    let outputs: Vec<String> = std::iter::once("q.purge_tag".to_owned())
        .chain((0..columns.len()).map(|i| format!("q.c{i}")))
        .collect();
    let order: Vec<String> = (0..live.len()).map(|i| format!("q.s{i}")).collect();
    format!(
        "SELECT {} FROM (\n    {}\n) AS q\nORDER BY {}",
        outputs.join(", "),
        branches.join("\n  UNION ALL\n    "),
        order.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::purge::{KeyColumn, TableNode};

    fn node(schema: &str, name: &str, key: &[&str], depth: usize) -> TableNode {
        TableNode {
            oid: 0,
            schema: schema.into(),
            name: name.into(),
            key: if key.is_empty() {
                RowKey::Ctid
            } else {
                RowKey::Primary(
                    key.iter()
                        .map(|k| KeyColumn {
                            name: (*k).into(),
                            sql_type: "bigint".into(),
                        })
                        .collect(),
                )
            },
            delete_triggers: Vec::new(),
            update_triggers: Vec::new(),
            row_security: false,
            row_estimate: 0,
            depth,
        }
    }

    fn edge(name: &str, child: usize, parent: usize, cc: &[&str], pc: &[&str]) -> FkEdge {
        FkEdge {
            name: name.into(),
            child,
            parent,
            child_columns: cc.iter().map(|s| (*s).into()).collect(),
            parent_columns: pc.iter().map(|s| (*s).into()).collect(),
            on_delete: FkAction::NoAction,
            set_columns: Vec::new(),
            nullable: false,
            deferrable: false,
            initially_deferred: false,
            indexed: true,
        }
    }

    fn keys(values: &[&str]) -> Vec<RootKey> {
        values.iter().map(|v| vec![(*v).to_owned()]).collect()
    }

    fn deletes(graph: &FkGraph, plan: &PurgePlan) -> Vec<String> {
        plan.steps
            .iter()
            .filter_map(|s| match s {
                PurgeStep::Delete { node } => Some(graph.nodes[*node].name.clone()),
                _ => None,
            })
            .collect()
    }

    fn blockers(plan: &PurgePlan) -> Vec<&SafetyWarning> {
        plan.warnings
            .iter()
            .filter(|w| w.severity == Severity::Blocker)
            .collect()
    }

    fn render(graph: &FkGraph, plan: &PurgePlan, k: &[RootKey]) -> String {
        script(graph, plan, k).render(graph, plan, k, &ScriptHeader::default())
    }

    /// Index of `needle` in `hay` (panics with context when missing).
    fn at(hay: &str, needle: &str) -> usize {
        hay.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not found in:\n{hay}"))
    }

    /// a <- b <- c
    fn linear() -> FkGraph {
        FkGraph {
            nodes: vec![
                node("public", "a", &["id"], 0),
                node("public", "b", &["id"], 1),
                node("public", "c", &["id"], 2),
            ],
            edges: vec![
                edge("b_a_fkey", 1, 0, &["a_id"], &["id"]),
                edge("c_b_fkey", 2, 1, &["b_id"], &["id"]),
            ],
        }
    }

    #[test]
    fn linear_chain_deletes_leaf_to_root() {
        let g = linear();
        let p = plan(&g, &Overrides::new());
        assert_eq!(deletes(&g, &p), ["c", "b", "a"]);
        assert!(blockers(&p).is_empty());
        assert_eq!(
            p.stages,
            [
                StageUnit::Plain(0),
                StageUnit::Plain(1),
                StageUnit::Plain(2)
            ]
        );
        let sql = render(&g, &p, &keys(&["1", "2"]));
        assert!(sql.starts_with("-- Cascade delete"));
        assert!(sql.contains("\nBEGIN;\n") && sql.trim_end().ends_with("COMMIT;"));
        assert!(sql.contains(
            "CREATE TEMP TABLE pg_temp._purge_0_a (id bigint, PRIMARY KEY (id)) ON COMMIT DROP;"
        ));
        assert!(sql.contains("INSERT INTO pg_temp._purge_0_a (id) VALUES\n    ('1'),\n    ('2');"));
        assert!(sql.contains(
            "INSERT INTO pg_temp._purge_1_b (id)\n    -- b_a_fkey: b.a_id -> a.id\n    SELECT DISTINCT c.id\n    FROM public.b AS c\n    JOIN pg_temp._purge_0_a AS p ON c.a_id = p.id;"
        ));
        let (c, b, a) = (
            at(&sql, "DELETE FROM public.c AS t"),
            at(&sql, "DELETE FROM public.b AS t"),
            at(&sql, "DELETE FROM public.a AS t"),
        );
        assert!(c < b && b < a);
        assert!(sql.contains(
            "DELETE FROM public.a AS t\nUSING pg_temp._purge_0_a AS p\nWHERE t.id = p.id;"
        ));
        // Staging comes before every step.
        assert!(at(&sql, "INSERT INTO pg_temp._purge_2_c") < c);
        // Never anything that bypasses constraints.
        assert!(!sql.contains("TRUNCATE") && !sql.contains("session_replication_role"));
    }

    #[test]
    fn diamond_dependency_is_staged_and_deleted_once() {
        // d -> b -> a, d -> c -> a
        let g = FkGraph {
            nodes: vec![
                node("public", "a", &["id"], 0),
                node("public", "b", &["id"], 1),
                node("public", "c", &["id"], 1),
                node("public", "d", &["id"], 2),
            ],
            edges: vec![
                edge("b_a", 1, 0, &["a_id"], &["id"]),
                edge("c_a", 2, 0, &["a_id"], &["id"]),
                edge("d_b", 3, 1, &["b_id"], &["id"]),
                edge("d_c", 3, 2, &["c_id"], &["id"]),
            ],
        };
        let p = plan(&g, &Overrides::new());
        assert_eq!(deletes(&g, &p), ["d", "b", "c", "a"]);
        assert!(p.shared[3] && !p.shared[1]);
        let sql = render(&g, &p, &keys(&["1"]));
        assert_eq!(sql.matches("DELETE FROM public.d").count(), 1);
        assert_eq!(sql.matches("INSERT INTO pg_temp._purge_3_d").count(), 1);
        let stage_d = &sql[at(&sql, "INSERT INTO pg_temp._purge_3_d")..];
        let stage_d = &stage_d[..at(stage_d, ";")];
        assert!(stage_d.contains("JOIN pg_temp._purge_1_b AS p ON c.b_id = p.id"));
        assert!(stage_d.contains("\n    UNION\n"));
        assert!(stage_d.contains("JOIN pg_temp._purge_2_c AS p ON c.c_id = p.id"));
        assert!(
            !stage_d.contains("DISTINCT"),
            "UNION already removes duplicates"
        );
    }

    #[test]
    fn composite_keys_and_foreign_keys() {
        let mut g = FkGraph {
            nodes: vec![
                node("public", "orders", &["tenant_id", "id"], 0),
                node("public", "lines", &["tenant_id", "order_id", "line_no"], 1),
            ],
            edges: vec![edge(
                "lines_order_fkey",
                1,
                0,
                &["tenant_id", "order_id"],
                &["tenant_id", "id"],
            )],
        };
        g.nodes[0].key = RowKey::Primary(vec![
            KeyColumn {
                name: "tenant_id".into(),
                sql_type: "integer".into(),
            },
            KeyColumn {
                name: "id".into(),
                sql_type: "uuid".into(),
            },
        ]);
        let p = plan(&g, &Overrides::new());
        let k = vec![vec!["7".to_owned(), "0b9a…".to_owned()]];
        let sql = render(&g, &p, &k);
        assert!(sql.contains(
            "CREATE TEMP TABLE pg_temp._purge_0_orders (tenant_id integer, id uuid, PRIMARY KEY (tenant_id, id))"
        ));
        assert!(sql.contains("VALUES\n    ('7', '0b9a…');"));
        assert!(sql.contains("ON c.tenant_id = p.tenant_id AND c.order_id = p.id"));
        assert!(sql.contains(
            "WHERE t.tenant_id = p.tenant_id AND t.order_id = p.order_id AND t.line_no = p.line_no;"
        ));
    }

    #[test]
    fn foreign_key_to_a_non_key_column_joins_the_parent() {
        let g = FkGraph {
            nodes: vec![
                node("public", "users", &["id"], 0),
                node("public", "logins", &["id"], 1),
            ],
            edges: vec![edge("logins_email_fkey", 1, 0, &["email"], &["email"])],
        };
        let p = plan(&g, &Overrides::new());
        let sql = render(&g, &p, &keys(&["1"]));
        assert!(sql.contains(
            "JOIN public.users AS pp ON c.email = pp.email\n    JOIN pg_temp._purge_0_users AS p ON pp.id = p.id"
        ));
    }

    #[test]
    fn self_reference_uses_recursive_staging_and_one_delete() {
        // comments.parent_id -> comments.id, under posts.
        let g = FkGraph {
            nodes: vec![
                node("public", "posts", &["id"], 0),
                node("public", "comments", &["id"], 1),
            ],
            edges: vec![
                edge("comments_post_fkey", 1, 0, &["post_id"], &["id"]),
                FkEdge {
                    nullable: true,
                    ..edge("comments_parent_fkey", 1, 1, &["parent_id"], &["id"])
                },
            ],
        };
        let p = plan(&g, &Overrides::new());
        assert_eq!(p.stages[1], StageUnit::Recursive { node: 1, edge: 1 });
        assert!(blockers(&p).is_empty());
        assert!(
            !p.steps
                .iter()
                .any(|s| matches!(s, PurgeStep::Update { .. })),
            "one DELETE removes a whole self-referencing subtree"
        );
        assert_eq!(deletes(&g, &p), ["comments", "posts"]);
        let sql = render(&g, &p, &keys(&["1"]));
        let entry = at(
            &sql,
            "INSERT INTO pg_temp._purge_1_comments (id)\n    -- comments_post_fkey",
        );
        let recursive = at(&sql, "WITH RECURSIVE r (id) AS (");
        assert!(entry < recursive);
        assert!(sql.contains("SELECT id FROM pg_temp._purge_1_comments\n    UNION\n        SELECT c.id\n        FROM public.comments AS c\n        JOIN r AS p ON c.parent_id = p.id"));
        assert!(sql.contains(
            "WHERE NOT EXISTS (SELECT 1 FROM pg_temp._purge_1_comments AS x WHERE x.id = r.id);"
        ));

        // Detaching the self-reference instead: replies are kept, unlinked.
        let mut o = Overrides::new();
        o.insert(g.edges[1].key(&g), EdgeOverride::SetNull);
        let p = plan(&g, &o);
        assert_eq!(p.stages[1], StageUnit::Plain(1));
        assert_eq!(
            p.steps[0],
            PurgeStep::Update {
                edge: 1,
                reason: UpdateReason::Detach
            }
        );
        let sql = render(&g, &p, &keys(&["1"]));
        assert!(!sql.contains("WITH RECURSIVE"));
        assert!(sql.contains(
            "UPDATE public.comments AS c\nSET parent_id = NULL\nFROM pg_temp._purge_1_comments AS p\nWHERE c.parent_id = p.id\n  AND NOT EXISTS (SELECT 1 FROM pg_temp._purge_1_comments AS x WHERE c.id = x.id);"
        ));
        assert!(at(&sql, "UPDATE public.comments") < at(&sql, "DELETE FROM public.comments"));
    }

    /// a <-> b with the given nullability / deferrability of b -> a.
    fn mutual(b_to_a_nullable: bool, b_to_a_deferrable: bool) -> FkGraph {
        FkGraph {
            nodes: vec![
                node("public", "a", &["id"], 0),
                node("public", "b", &["id"], 1),
            ],
            edges: vec![
                FkEdge {
                    nullable: b_to_a_nullable,
                    deferrable: b_to_a_deferrable,
                    ..edge("b_a_fkey", 1, 0, &["a_id"], &["id"])
                },
                edge("a_b_fkey", 0, 1, &["b_id"], &["id"]),
            ],
        }
    }

    #[test]
    fn mutual_cycle_with_a_nullable_edge_is_broken_by_update() {
        let g = mutual(true, false);
        let p = plan(&g, &Overrides::new());
        assert!(blockers(&p).is_empty());
        assert!(p.in_cycle[0] && p.in_cycle[1]);
        assert_eq!(p.stages, [StageUnit::Loop(vec![0, 1])]);
        assert_eq!(
            p.steps[0],
            PurgeStep::Update {
                edge: 0,
                reason: UpdateReason::CycleBreak
            }
        );
        // With b -> a nulled, a's rows go first, then b's (b <- a remains).
        assert_eq!(deletes(&g, &p), ["a", "b"]);
        let sql = render(&g, &p, &keys(&["1"]));
        assert!(sql.contains("DO $purge$\nDECLARE"));
        assert!(sql.contains("EXIT WHEN _purge_total = 0;"));
        assert!(sql.contains(
            "UPDATE public.b AS c\nSET a_id = NULL\nFROM pg_temp._purge_1_b AS x, pg_temp._purge_0_a AS p\nWHERE c.id = x.id AND c.a_id = p.id;"
        ));
        let update = at(&sql, "UPDATE public.b");
        assert!(update < at(&sql, "DELETE FROM public.a"));
        assert!(at(&sql, "DELETE FROM public.a") < at(&sql, "DELETE FROM public.b"));
    }

    #[test]
    fn mutual_cycle_of_not_null_edges_is_a_blocker() {
        let g = mutual(false, false);
        let p = plan(&g, &Overrides::new());
        let b = blockers(&p);
        assert_eq!(b.len(), 1);
        assert!(b[0].title.contains("public.a, public.b"));
        assert!(b[0].detail.contains("b_a_fkey") && b[0].detail.contains("a_b_fkey"));
        assert!(p.has_blockers());
        // Both tables are still listed, so the order view is complete.
        assert_eq!(deletes(&g, &p).len(), 2);
        assert!(render(&g, &p, &keys(&["1"])).contains("-- BLOCKER: Unbreakable"));
    }

    #[test]
    fn mutual_cycle_with_a_deferrable_edge_is_deferred() {
        let g = mutual(false, true);
        let p = plan(&g, &Overrides::new());
        assert!(blockers(&p).is_empty());
        assert_eq!(p.steps[0], PurgeStep::Defer { edge: 0 });
        assert!(
            render(&g, &p, &keys(&["1"])).contains("SET CONSTRAINTS public.b_a_fkey DEFERRED;")
        );
        assert!(
            p.warnings
                .iter()
                .any(|w| w.title.starts_with("Constraints deferred"))
        );
    }

    #[test]
    fn set_null_override_detaches_and_prunes_the_subtree() {
        // a <- b <- c ; detach b -> a: b keeps its rows, c is untouched.
        let mut g = linear();
        g.edges[0].nullable = true;
        let mut o = Overrides::new();
        o.insert(g.edges[0].key(&g), EdgeOverride::SetNull);
        let p = plan(&g, &o);
        assert_eq!(p.deleted, [true, false, false]);
        assert_eq!(deletes(&g, &p), ["a"]);
        assert_eq!(
            p.steps[0],
            PurgeStep::Update {
                edge: 0,
                reason: UpdateReason::Detach
            }
        );
        let sql = render(&g, &p, &keys(&["1"]));
        assert!(sql.contains(
            "UPDATE public.b AS c\nSET a_id = NULL\nFROM pg_temp._purge_0_a AS p\nWHERE c.a_id = p.id;"
        ));
        assert!(!sql.contains("_purge_1_b") && !sql.contains("_purge_2_c"));
        assert!(!sql.contains("public.c"));

        // The override is ignored for a NOT NULL foreign key.
        let g = linear();
        let mut o = Overrides::new();
        o.insert(g.edges[0].key(&g), EdgeOverride::SetNull);
        assert_eq!(plan(&g, &o).deleted, [true, true, true]);
    }

    #[test]
    fn database_actions_become_explicit_statements() {
        let mut g = linear();
        g.edges[0].on_delete = FkAction::Cascade;
        g.edges[1].on_delete = FkAction::SetNull;
        g.edges[1].nullable = true;
        let p = plan(&g, &Overrides::new());
        assert_eq!(p.deleted, [true, true, false]);
        assert_eq!(
            p.steps,
            [
                PurgeStep::Update {
                    edge: 1,
                    reason: UpdateReason::DbSetNull
                },
                PurgeStep::Delete { node: 1 },
                PurgeStep::Delete { node: 0 },
            ]
        );
        let sql = render(&g, &p, &keys(&["1"]));
        assert!(sql.contains("-- delete public.b [DB CASCADE]"));
        assert!(sql.contains("ON DELETE SET NULL, done explicitly: c_b_fkey"));
        // Overriding DB SET NULL to delete follows the edge again.
        let mut o = Overrides::new();
        o.insert(g.edges[1].key(&g), EdgeOverride::Delete);
        assert_eq!(plan(&g, &o).deleted, [true, true, true]);
    }

    #[test]
    fn identifiers_are_quoted() {
        let mut g = FkGraph {
            nodes: vec![
                node("Sales", "Order", &["Id"], 0),
                node("Sales", "user", &["select"], 1),
            ],
            edges: vec![edge("User->Order", 1, 0, &["order"], &["Id"])],
        };
        g.edges[0].nullable = true;
        let p = plan(&g, &Overrides::new());
        let sql = render(&g, &p, &keys(&["it's"]));
        assert!(sql.contains("CREATE TEMP TABLE pg_temp.\"_purge_0_Order\" (\"Id\" bigint"));
        assert!(sql.contains("VALUES\n    ('it''s');"));
        assert!(sql.contains("FROM \"Sales\".\"user\" AS c"));
        assert!(sql.contains("ON c.\"order\" = p.\"Id\""));
        assert!(sql.contains("DELETE FROM \"Sales\".\"user\" AS t\nUSING pg_temp._purge_1_user AS p\nWHERE t.\"select\" = p.\"select\";"));
        // Constraint names in SET CONSTRAINTS are quoted too.
        assert_eq!(g.edges[0].qualified_name(&g), "\"Sales\".\"User->Order\"");
    }

    #[test]
    fn tables_without_a_key_use_ctid() {
        let g = FkGraph {
            nodes: vec![
                node("public", "a", &["id"], 0),
                node("public", "log", &[], 1),
            ],
            edges: vec![edge("log_a_fkey", 1, 0, &["a_id"], &["id"])],
        };
        let p = plan(&g, &Overrides::new());
        let sql = render(&g, &p, &keys(&["1"]));
        assert!(
            sql.contains("CREATE TEMP TABLE pg_temp._purge_1_log (_ctid tid, PRIMARY KEY (_ctid))")
        );
        assert!(sql.contains("SELECT DISTINCT c.ctid\n"));
        assert!(sql.contains("WHERE t.ctid = p._ctid;"));
        assert!(sql.contains("-- WARNING: some tables have no primary key"));
        assert!(
            p.warnings
                .iter()
                .any(|w| w.title == "Tables without a primary key")
        );
    }

    #[test]
    fn long_names_fit_the_identifier_limit() {
        let long = "x".repeat(63);
        let g = FkGraph {
            nodes: vec![node("public", &long, &["id"], 0)],
            edges: Vec::new(),
        };
        let name = staging_table(&g, 0);
        let bare = name.trim_start_matches("pg_temp.");
        assert_eq!(bare.len(), MAX_IDENTIFIER_BYTES);
        assert!(bare.starts_with("_purge_0_xxx"));
    }

    #[test]
    fn seeds_are_chunked() {
        let g = linear();
        let p = plan(&g, &Overrides::new());
        let k: Vec<RootKey> = (0..SEED_CHUNK + 5).map(|i| vec![i.to_string()]).collect();
        let s = script(&g, &p, &k);
        let seeds: Vec<_> = s
            .statements
            .iter()
            .filter(|s| s.kind == StatementKind::Seed)
            .collect();
        assert_eq!(seeds.len(), 2);
        assert!(seeds[1].comment.starts_with("root rows 1001-1005 of 1005"));
    }

    #[test]
    fn filter_seed_wraps_the_condition() {
        let g = linear();
        let p = plan(&g, &Overrides::new());
        let st = staging_statements(
            &g,
            &p,
            Seed::Filter {
                filter: "status = 'PENDING' -- old\n",
                limit: 10,
            },
            None,
        );
        let seed = st.iter().find(|s| s.kind == StatementKind::Seed).unwrap();
        assert_eq!(
            seed.sql,
            "INSERT INTO pg_temp._purge_0_a (id)\nSELECT id\nFROM public.a\nWHERE (\nstatus = 'PENDING' -- old\n)\nORDER BY id\nLIMIT 11"
        );
    }

    #[test]
    fn three_table_cycle_uses_a_loop_and_one_break() {
        // a <- b <- c <- a (c -> a closes the cycle) under root r.
        let g = FkGraph {
            nodes: vec![
                node("public", "r", &["id"], 0),
                node("public", "a", &["id"], 1),
                node("public", "b", &["id"], 2),
                node("public", "c", &["id"], 3),
            ],
            edges: vec![
                edge("a_r", 1, 0, &["r_id"], &["id"]),
                edge("b_a", 2, 1, &["a_id"], &["id"]),
                FkEdge {
                    nullable: true,
                    ..edge("c_b", 3, 2, &["b_id"], &["id"])
                },
                edge("a_c", 1, 3, &["c_id"], &["id"]),
            ],
        };
        let p = plan(&g, &Overrides::new());
        assert!(blockers(&p).is_empty());
        assert_eq!(
            p.stages,
            [StageUnit::Plain(0), StageUnit::Loop(vec![1, 2, 3])]
        );
        let breaks: Vec<_> = p
            .steps
            .iter()
            .filter(|s| {
                matches!(
                    s,
                    PurgeStep::Update {
                        reason: UpdateReason::CycleBreak,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(breaks.len(), 1);
        // Remaining order constraints: b <- a? no: a <- b and a <- c... b must
        // wait for nothing once c -> b is nulled: c deleted before a, b before a.
        let order = deletes(&g, &p);
        let pos = |n: &str| order.iter().position(|x| x == n).unwrap();
        assert!(pos("b") < pos("a") && pos("a") < pos("c") && pos("c") < pos("r"));
    }

    #[test]
    fn stage_closure_only_includes_ancestors() {
        // a <- b <- c, a <- d
        let mut g = linear();
        g.nodes.push(node("public", "d", &["id"], 1));
        g.edges.push(edge("d_a", 3, 0, &["a_id"], &["id"]));
        let p = plan(&g, &Overrides::new());
        assert_eq!(
            stage_closure(&g, &p, 2).into_iter().collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(
            stage_closure(&g, &p, 3).into_iter().collect::<Vec<_>>(),
            [0, 3]
        );
        let only = stage_closure(&g, &p, 3);
        let st = staging_statements(&g, &p, Seed::Keys(&keys(&["1"])), Some(&only));
        assert!(!st.iter().any(|s| s.sql.contains("_purge_1_b")));
    }

    #[test]
    fn rows_query_lists_deleted_and_detached_rows() {
        let mut g = linear();
        g.edges[1].nullable = true;
        let mut o = Overrides::new();
        o.insert(g.edges[1].key(&g), EdgeOverride::SetNull);
        let p = plan(&g, &o);
        let sql = rows_sql(&g, &p, 2, false, Some((250, 250)));
        assert!(sql.contains("'set null: c_b_fkey'::text AS \"purge action\""));
        assert!(sql.contains("c.id::text AS \"purge key 1\", c.id AS \"purge sort 1\", c.*"));
        assert!(
            sql.ends_with("ORDER BY q.\"purge sort 1\", q.\"purge action\"\nLIMIT 250 OFFSET 250")
        );
        let sql = rows_sql(&g, &p, 1, false, None);
        assert!(sql.contains("'delete'::text"));
        assert!(!sql.contains("LIMIT"));
    }

    #[test]
    fn output_is_deterministic() {
        let g = mutual(true, false);
        let p1 = plan(&g, &Overrides::new());
        let p2 = plan(&g, &Overrides::new());
        assert_eq!(p1, p2);
        assert_eq!(
            render(&g, &p1, &keys(&["1"])),
            render(&g, &p2, &keys(&["1"]))
        );
    }

    #[test]
    fn filter_validation() {
        assert!(validate_filter("status = 'PENDING' AND created_at < now()").is_ok());
        assert!(validate_filter("note = 'a;b' AND \"we;ird\" IS NULL -- ;\n").is_ok());
        assert!(validate_filter("x = $$a;b$$ AND y = $t$;$t$ /* ; /* ; */ */").is_ok());
        assert!(validate_filter("note = E'it\\'s;' AND n IN (1, 2)").is_ok());
        assert!(validate_filter("id = $1").is_ok());
        assert!(validate_filter("true; DROP TABLE x").is_err());
        assert!(validate_filter("1 = 1) OR (1 = 1").is_err());
        assert!(validate_filter("(a = 1").is_err());
        assert!(validate_filter("a = 'open").is_err());
        assert!(validate_filter("a = 1 /* open").is_err());
    }

    #[test]
    fn impact_warnings_report_size_and_limit() {
        let g = linear();
        let impact = Impact {
            deleted: vec![600, 600, 0],
            updated: vec![0, 0, 0],
            ..Impact::default()
        };
        let w = impact_warnings(&g, &impact, 1000, true, 600);
        assert_eq!(w.len(), 2);
        assert!(w[0].title.contains("1200 rows"));
        assert!(w[1].title.contains("600 rows"));
        assert!(impact_warnings(&g, &impact, 5000, false, 600).is_empty());
    }
}
