//! Sub-graph evaluator trait + shared extraction helpers for openEO
//! process sub-callbacks (the inner `process_graph` blob nested inside
//! arguments like `reducer.process_graph`, `apply.process.process_graph`,
//! mask callbacks, etc).
//!
//! ## Why a shared module
//!
//! Three sites used to hand-roll the same three steps:
//!   1. Pull `process_graph` out of the wrapping `{"process_graph": {…}}`
//!      envelope.
//!   2. Walk its nodes looking for the single `result: true` node.
//!   3. Pull the result node's `process_id`.
//!
//! Each site enforced the **A4+A5** invariant ("real sub-callback, not a
//! metadata pass-through") with a slightly different error message and a
//! slightly different shape check. This module centralises the contract so
//! the invariants live in one place.
//!
//! This module is also the live home of the per-pixel scalar-callback
//! interpreter (`eval_apply_subgraph` + `apply_pure_numeric_op`, moved
//! here from eval_apply.rs) and of the shared scalar-op name table
//! (`is_reducer_scalar_op`) that eval_reduce's parse-time validation
//! consumes. eval_reduce keeps its own f32 dispatch arms so reducer
//! numerics stay bit-identical (f32 vs f64 kernels must not be merged).
//!
//! The outer-walker **P0-3** short-circuit (sub-callback `process_graph`
//! keys must not leak into the outer topological sort) lives in
//! `process_graph.rs::collect_in_value` and is unchanged by this module —
//! we only deal with the *inner* world after that short-circuit has fired.

use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};

use crate::executor::ExecError;
use crate::process_graph::MAX_SUBGRAPH_DEPTH;

/// Result of evaluating a sub-callback against its inner-parameter bindings.
// Intentional shared-infra scaffold: exercised by this module's tests but not
// yet wired into the non-test binary (the live per-pixel interpreter is
// `eval_apply_subgraph` below; eval_reduce inlines its own f32 walk for
// bit-identical reducer numerics). Retained for reuse.
#[allow(dead_code)]
pub type SubGraphResult = Result<Value, ExecError>;

/// Evaluator for openEO process sub-graphs.
///
/// The live per-pixel interpreter is the free function
/// `eval_apply_subgraph` below (f64, memoised, cycle-checked). The
/// reducer-name lookup in `eval_reduce` does NOT need this trait — it
/// only needs the shared `require_subgraph` + `find_unique_result_node`
/// helpers plus the `is_reducer_scalar_op` name table below.
///
/// Reason: keeping the trait surface minimal avoids forcing the reducer
/// path through a per-pixel `Value` round-trip just for the sake of
/// reuse — that would regress performance for zero invariant payoff.
#[allow(dead_code)]
pub trait SubGraphEvaluator {
    /// Evaluate the sub-graph rooted at `graph` against inner-parameter
    /// bindings `params`. The conventional inner-param key is `"data"`
    /// for reducers and `"x"` for per-pixel `apply`.
    fn evaluate_subgraph(
        &self,
        graph: &Value,
        params: BTreeMap<String, Value>,
    ) -> SubGraphResult;
}

/// Validate that `value` contains a real `process_graph` object (not just
/// a metadata pass-through). Returns the inner graph `Map`.
///
/// **A4+A5 invariant**: sub-callbacks like `reducer` MUST carry a real
/// `process_graph` — `reduce_dimension` without one is rejected here
/// (was rejected per-site before this refactor).
pub fn require_subgraph<'a>(
    value: &'a Value,
    field_name: &str,
) -> Result<&'a Map<String, Value>, ExecError> {
    let pg = value
        .get("process_graph")
        .and_then(|v| v.as_object())
        .ok_or_else(|| {
            ExecError::InvalidGraph(format!(
                "{field_name}: must be a Process with `process_graph` sub-callback"
            ))
        })?;
    if pg.is_empty() {
        return Err(ExecError::InvalidGraph(format!(
            "{field_name}: process_graph is empty"
        )));
    }
    Ok(pg)
}

/// Find the single `result: true` node in a sub-graph's node map and
/// return `(id, node)`. Returns `InvalidGraph` if no result node exists
/// or if more than one is marked.
///
/// Centralises the "exactly one result" rule that was previously
/// open-coded in eval_apply + eval_reduce with subtly different error
/// strings.
pub fn find_unique_result_node<'a>(
    graph: &'a Map<String, Value>,
    field_name: &str,
) -> Result<(&'a str, &'a Value), ExecError> {
    let mut result: Option<(&str, &Value)> = None;
    for (id, node) in graph {
        if node
            .get("result")
            .and_then(|r| r.as_bool())
            .unwrap_or(false)
        {
            if result.is_some() {
                return Err(ExecError::InvalidGraph(format!(
                    "{field_name}: process_graph has multiple result nodes"
                )));
            }
            result = Some((id.as_str(), node));
        }
    }
    result.ok_or_else(|| {
        ExecError::InvalidGraph(format!(
            "{field_name}: process_graph has no `result: true` node"
        ))
    })
}

/// Pull the `process_id` string from a sub-graph result node.
///
/// Returns `InvalidGraph` if the field is missing or non-string.
pub fn result_process_id<'a>(
    node: &'a Value,
    field_name: &str,
) -> Result<&'a str, ExecError> {
    node.get("process_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            ExecError::InvalidGraph(format!(
                "{field_name}: result node has no `process_id`"
            ))
        })
}

// ---------------------------------------------------------------------
// Live per-pixel scalar-callback interpreter (moved from eval_apply.rs)
// ---------------------------------------------------------------------

/// Evaluate the `apply.process.process_graph` sub-callback against a
/// single pixel value `x`.
///
/// Returns the result-node's f64 value.
///
/// **Note**: `sub_pg` is the BARE inner-node map (already unwrapped from
/// the `{"process_graph": {…}}` envelope by the caller). Extraction and
/// result-node discovery delegate to `find_unique_result_node`
/// so apply + reduce_dimension share the same validation contract.
pub fn eval_apply_subgraph(sub_pg: &Value, x: f64) -> Result<f64, ExecError> {
    let pg = sub_pg
        .as_object()
        .ok_or_else(|| ExecError::InvalidGraph(
            "apply: process_graph must be an object".into(),
        ))?;
    if pg.is_empty() {
        return Err(ExecError::InvalidGraph(
            "apply: process_graph is empty".into(),
        ));
    }
    // Shared result-node discovery (also enforces uniqueness).
    let (result_id, _) = find_unique_result_node(pg, "apply")?;

    // Memo: each node's computed f64.
    let mut memo: HashMap<String, f64> = HashMap::new();
    let mut in_progress: Vec<String> = Vec::new();
    let result_owned = result_id.to_string();
    eval_node_inline(&result_owned, pg, &mut memo, &mut in_progress, x)
}

/// A resolved argument value — either a scalar f64 or an array of f64s
/// (for `data: [a, b]` shapes used by arithmetic/comparison processes).
#[derive(Clone, Debug)]
enum ArgVal {
    Num(f64),
    Arr(Vec<f64>),
}

impl ArgVal {
    fn as_num(&self, who: &str) -> Result<f64, ExecError> {
        match self {
            ArgVal::Num(n) => Ok(*n),
            ArgVal::Arr(_) => Err(ExecError::InvalidGraph(format!(
                "apply: `{who}` expected scalar, got array"
            ))),
        }
    }
    fn as_pair(&self, who: &str) -> Result<(f64, f64), ExecError> {
        match self {
            ArgVal::Arr(v) if v.len() == 2 => Ok((v[0], v[1])),
            _ => Err(ExecError::InvalidGraph(format!(
                "apply: `{who}` expected 2-element array"
            ))),
        }
    }
}

fn resolve_arg_value(
    v: &Value,
    nodes: &Map<String, Value>,
    memo: &mut HashMap<String, f64>,
    in_progress: &mut Vec<String>,
    x: f64,
) -> Result<ArgVal, ExecError> {
    if let Some(n) = v.as_f64() {
        return Ok(ArgVal::Num(n));
    }
    if let Some(obj) = v.as_object() {
        // `from_parameter: "<name>"` → the per-pixel value. openEO's `apply`
        // callback declares a single data parameter (conventionally `x`); we
        // bind WHATEVER name the callback uses to the pixel value so graphs
        // authored with a different parameter name (L1, process audit) work
        // instead of erroring.
        if obj.get("from_parameter").and_then(|v| v.as_str()).is_some() {
            return Ok(ArgVal::Num(x));
        }
        // `from_node: "<id>"` → recurse.
        if let Some(Value::String(target)) = obj.get("from_node") {
            let val = eval_node_inline(target, nodes, memo, in_progress, x)?;
            return Ok(ArgVal::Num(val));
        }
        return Err(ExecError::InvalidGraph(format!(
            "apply: unsupported argument shape: {v}"
        )));
    }
    if let Some(arr) = v.as_array() {
        let mut out = Vec::with_capacity(arr.len());
        for elem in arr {
            match resolve_arg_value(elem, nodes, memo, in_progress, x)? {
                ArgVal::Num(n) => out.push(n),
                ArgVal::Arr(_) => return Err(ExecError::InvalidGraph(
                    "apply: nested arrays not supported in sub-graph arguments".into(),
                )),
            }
        }
        return Ok(ArgVal::Arr(out));
    }
    if v.is_null() {
        return Err(ExecError::InvalidGraph(
            "apply: null argument value".into(),
        ));
    }
    Err(ExecError::InvalidGraph(format!(
        "apply: unsupported argument value: {v}"
    )))
}

// Inline recursion helper so eval_node can call across module boundary
// without re-entering the public entry point.
fn eval_node_inline(
    id: &str,
    nodes: &Map<String, Value>,
    memo: &mut HashMap<String, f64>,
    in_progress: &mut Vec<String>,
    x: f64,
) -> Result<f64, ExecError> {
    if let Some(v) = memo.get(id) {
        return Ok(*v);
    }
    if in_progress.iter().any(|n| n == id) {
        return Err(ExecError::InvalidGraph(format!(
            "apply: cycle detected at node `{id}`"
        )));
    }
    in_progress.push(id.to_string());
    let node = nodes.get(id).ok_or_else(|| ExecError::InvalidGraph(format!(
        "apply: unknown node reference `{id}`"
    )))?;
    let pid = node
        .get("process_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ExecError::InvalidGraph(format!(
            "apply: node `{id}` has no process_id"
        )))?;
    let args_obj = node
        .get("arguments")
        .and_then(|v| v.as_object())
        .ok_or_else(|| ExecError::InvalidGraph(format!(
            "apply: node `{id}` has no arguments object"
        )))?;
    let mut resolved: BTreeMap<String, ArgVal> = BTreeMap::new();
    for (k, v) in args_obj {
        let r = resolve_arg_value(v, nodes, memo, in_progress, x)?;
        resolved.insert(k.clone(), r);
    }
    let value = apply_pure_numeric_op(pid, &resolved)?;
    in_progress.pop();
    memo.insert(id.to_string(), value);
    Ok(value)
}

/// Pure-numeric per-pixel kernel dispatch. Both `(x, y)` named-arg and
/// `data: [a, b]` array-arg shapes are supported for binary processes.
fn apply_pure_numeric_op(
    process_id: &str,
    args: &BTreeMap<String, ArgVal>,
) -> Result<f64, ExecError> {
    // Helpers to pull the two-operand shape: either (x, y) named or
    // `data: [a, b]` array.
    let two = |who: &str| -> Result<(f64, f64), ExecError> {
        if let (Some(x), Some(y)) = (args.get("x"), args.get("y")) {
            return Ok((x.as_num("x")?, y.as_num("y")?));
        }
        if let Some(d) = args.get("data") {
            return d.as_pair(who);
        }
        Err(ExecError::InvalidGraph(format!(
            "apply: `{who}` needs `x`+`y` or `data: [a, b]`"
        )))
    };
    let one = |who: &str| -> Result<f64, ExecError> {
        if let Some(x) = args.get("x") {
            return x.as_num("x");
        }
        if let Some(d) = args.get("data") {
            return d.as_num("data");
        }
        Err(ExecError::InvalidGraph(format!(
            "apply: `{who}` needs `x` or `data`"
        )))
    };

    Ok(match process_id {
        // arithmetic
        "add" => { let (x, y) = two("add")?; x + y }
        "subtract" => { let (x, y) = two("subtract")?; x - y }
        "multiply" => { let (x, y) = two("multiply")?; x * y }
        "divide" => {
            let (x, y) = two("divide")?;
            if y == 0.0 {
                // B4: pixel-specific arithmetic error — swallowed → NA.
                return Err(ExecError::PerPixelComputation("apply: divide by zero".into()));
            }
            x / y
        }
        "power" => {
            // openEO `power(base, p)`: prefer named `base`+`p`, fall back to `x`+`y`.
            let base = args
                .get("base")
                .or_else(|| args.get("x"))
                .ok_or_else(|| ExecError::InvalidGraph("apply: `power` needs `base` or `x`".into()))?
                .as_num("base")?;
            let p = args
                .get("p")
                .or_else(|| args.get("y"))
                .ok_or_else(|| ExecError::InvalidGraph("apply: `power` needs `p` or `y`".into()))?
                .as_num("p")?;
            base.powf(p)
        }
        "absolute" | "abs" => one("absolute")?.abs(),
        "ln" => one("ln")?.ln(),
        "log" => {
            // openEO `log(x, base)`.
            let x = args
                .get("x")
                .or_else(|| args.get("data"))
                .ok_or_else(|| ExecError::InvalidGraph("apply: `log` needs `x` or `data`".into()))?
                .as_num("x")?;
            let base = args
                .get("base")
                .or_else(|| args.get("y"))
                .ok_or_else(|| ExecError::InvalidGraph("apply: `log` needs `base` or `y`".into()))?
                .as_num("base")?;
            x.log(base)
        }
        "exp" => one("exp")?.exp(),

        // comparison → 0.0 / 1.0
        "eq" => { let (x, y) = two("eq")?; if (x - y).abs() < 1e-9 { 1.0 } else { 0.0 } }
        "neq" => { let (x, y) = two("neq")?; if (x - y).abs() >= 1e-9 { 1.0 } else { 0.0 } }
        "lt" => { let (x, y) = two("lt")?; if x < y  { 1.0 } else { 0.0 } }
        "lte" => { let (x, y) = two("lte")?; if x <= y { 1.0 } else { 0.0 } }
        "gt" => { let (x, y) = two("gt")?; if x > y  { 1.0 } else { 0.0 } }
        "gte" => { let (x, y) = two("gte")?; if x >= y { 1.0 } else { 0.0 } }

        // boolean (treat non-zero as true)
        "and" => { let (x, y) = two("and")?; if x != 0.0 && y != 0.0 { 1.0 } else { 0.0 } }
        "or" => { let (x, y) = two("or")?; if x != 0.0 || y != 0.0 { 1.0 } else { 0.0 } }
        "not" => { let x = one("not")?; if x == 0.0 { 1.0 } else { 0.0 } }

        // statistics
        "max" => { let (x, y) = two("max")?; x.max(y) }
        "min" => { let (x, y) = two("min")?; x.min(y) }
        "clip" => {
            let x = args
                .get("x")
                .or_else(|| args.get("data"))
                .ok_or_else(|| ExecError::InvalidGraph("apply: `clip` needs `x` or `data`".into()))?
                .as_num("x")?;
            let lo = args
                .get("min")
                .ok_or_else(|| ExecError::InvalidGraph("apply: `clip` needs `min`".into()))?
                .as_num("min")?;
            let hi = args
                .get("max")
                .ok_or_else(|| ExecError::InvalidGraph("apply: `clip` needs `max`".into()))?
                .as_num("max")?;
            x.clamp(lo, hi)
        }
        "linear_scale_range" => {
            let x = args
                .get("x")
                .or_else(|| args.get("data"))
                .ok_or_else(|| ExecError::InvalidGraph("apply: `linear_scale_range` needs `x` or `data`".into()))?
                .as_num("x")?;
            let in_min = args.get("inputMin")
                .ok_or_else(|| ExecError::InvalidGraph("apply: `linear_scale_range` needs `inputMin`".into()))?
                .as_num("inputMin")?;
            let in_max = args.get("inputMax")
                .ok_or_else(|| ExecError::InvalidGraph("apply: `linear_scale_range` needs `inputMax`".into()))?
                .as_num("inputMax")?;
            let out_min = args.get("outputMin").map(|v| v.as_num("outputMin")).transpose()?.unwrap_or(0.0);
            let out_max = args.get("outputMax").map(|v| v.as_num("outputMax")).transpose()?.unwrap_or(1.0);
            if (in_max - in_min).abs() < 1e-12 {
                return Err(ExecError::InvalidGraph(
                    "apply: linear_scale_range: inputMin == inputMax".into(),
                ));
            }
            (x - in_min) * (out_max - out_min) / (in_max - in_min) + out_min
        }

        // M1 (process audit): the apply kernel previously supported a
        // SMALLER set than the top-level registry, so a callback using e.g.
        // `normalized_difference` or `arctan` failed. These arms close that
        // gap — the apply / reduce sub-evaluators and the registry now accept
        // the same pure-numeric process set.
        "mod" => { let (x, y) = two("mod")?; x - y * (x / y).floor() }
        "sgn" | "sign" => one("sgn")?.signum(),
        "floor" => one("floor")?.floor(),
        "ceil" => one("ceil")?.ceil(),
        "int" => one("int")?.trunc(),
        "round" => {
            let x = one("round")?;
            let p = args.get("p").and_then(|v| v.as_num("p").ok()).unwrap_or(0.0);
            let factor = 10f64.powi(p as i32);
            (x * factor).round_ties_even() / factor
        }
        "sqrt" => one("sqrt")?.sqrt(),
        "normalized_difference" => {
            let (x, y) = two("normalized_difference")?;
            let denom = x + y;
            if denom == 0.0 {
                return Err(ExecError::PerPixelComputation(
                    "apply: normalized_difference x + y == 0".into(),
                ));
            }
            (x - y) / denom
        }
        "between" => {
            let x = args.get("x").or_else(|| args.get("data"))
                .ok_or_else(|| ExecError::InvalidGraph("apply: `between` needs `x`".into()))?
                .as_num("x")?;
            let lo = args.get("min")
                .ok_or_else(|| ExecError::InvalidGraph("apply: `between` needs `min`".into()))?
                .as_num("min")?;
            let hi = args.get("max")
                .ok_or_else(|| ExecError::InvalidGraph("apply: `between` needs `max`".into()))?
                .as_num("max")?;
            if x >= lo && x <= hi { 1.0 } else { 0.0 }
        }
        "cos" => one("cos")?.cos(),
        "sin" => one("sin")?.sin(),
        "tan" => one("tan")?.tan(),
        "arccos" => one("arccos")?.acos(),
        "arcsin" => one("arcsin")?.asin(),
        "arctan" => one("arctan")?.atan(),
        "arctan2" => {
            // spec param names (y, x); also accept data:[y, x].
            if let (Some(y), Some(x)) = (args.get("y"), args.get("x")) {
                y.as_num("y")?.atan2(x.as_num("x")?)
            } else {
                let (y, x) = two("arctan2")?;
                y.atan2(x)
            }
        }

        other => {
            return Err(ExecError::InvalidGraph(format!(
                "apply: unsupported sub-process `{other}`"
            )));
        }
    })
}

/// Shared scalar-op name table: the pure-numeric process names accepted
/// inside a `reduce_dimension` reducer sub-graph (a strict subset of the
/// `apply_pure_numeric_op` kernel above — eval_reduce keeps its own f32
/// dispatch arms so reducer numerics stay bit-identical; widening this
/// set would turn parse-time InvalidGraph into silent per-pixel NA).
pub(super) fn is_reducer_scalar_op(pid: &str) -> bool {
    matches!(
        pid,
        "add" | "subtract" | "multiply" | "divide" | "power" | "absolute"
            | "clip" | "min" | "max" | "sqrt" | "exp" | "ln"
            | "mod" | "sgn" | "sign" | "floor" | "ceil" | "int" | "round"
            | "normalized_difference" | "between"
            | "cos" | "sin" | "tan" | "arccos" | "arcsin" | "arctan" | "arctan2"
    )
}

// ---------------------------------------------------------------------
// Default per-pixel evaluator
// ---------------------------------------------------------------------

/// Canonical `SubGraphEvaluator` impl: walks an openEO sub-graph node by
/// node, resolving `from_parameter` against an inner-namespace
/// `params` map and `from_node` references against memoised intermediate
/// values.
///
/// Scaffold impl retained for its tests + depth-guard reference; the live
/// per-pixel path is `eval_apply_subgraph` above (f64-specialised, no
/// `Value` round-trip per pixel).
#[derive(Debug, Default, Clone, Copy)]
#[allow(dead_code)]
pub struct DefaultSubGraphEvaluator;

#[allow(dead_code)]
impl SubGraphEvaluator for DefaultSubGraphEvaluator {
    fn evaluate_subgraph(
        &self,
        graph: &Value,
        params: BTreeMap<String, Value>,
    ) -> SubGraphResult {
        // Accept either the wrapped `{"process_graph": {…}}` envelope or
        // the bare inner node map — eval_apply calls us with the inner
        // map already extracted (legacy shape), the reducer parser calls
        // us with the wrapper.
        let nodes_map: &Map<String, Value> = if let Some(obj) = graph.as_object() {
            if obj.contains_key("process_graph") {
                require_subgraph(graph, "subgraph")?
            } else {
                obj
            }
        } else {
            return Err(ExecError::InvalidGraph(
                "subgraph: process_graph must be an object".into(),
            ));
        };

        let (result_id, _) = find_unique_result_node(nodes_map, "subgraph")?;

        let mut memo: std::collections::HashMap<String, Value> =
            std::collections::HashMap::new();
        let mut in_progress: Vec<String> = Vec::new();
        let result_owned = result_id.to_string();
        // Per-sub-graph depth budget — restarts at 0 on every entry so a
        // legitimately deep sub-graph nested inside an outer walk is not
        // penalised by the outer walker's separate budget.
        eval_node_value(&result_owned, nodes_map, &params, &mut memo, &mut in_progress, 0)
    }
}

#[allow(dead_code)]
fn eval_node_value(
    id: &str,
    nodes: &Map<String, Value>,
    params: &BTreeMap<String, Value>,
    memo: &mut std::collections::HashMap<String, Value>,
    in_progress: &mut Vec<String>,
    depth: usize,
) -> SubGraphResult {
    if depth > MAX_SUBGRAPH_DEPTH {
        return Err(ExecError::InvalidGraph(format!(
            "subgraph: argument/from_node recursion exceeded depth limit ({MAX_SUBGRAPH_DEPTH})"
        )));
    }
    if let Some(v) = memo.get(id) {
        return Ok(v.clone());
    }
    if in_progress.iter().any(|n| n == id) {
        return Err(ExecError::InvalidGraph(format!(
            "subgraph: cycle detected at node `{id}`"
        )));
    }
    in_progress.push(id.to_string());
    let node = nodes.get(id).ok_or_else(|| {
        ExecError::InvalidGraph(format!("subgraph: unknown node reference `{id}`"))
    })?;
    let pid = node
        .get("process_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            ExecError::InvalidGraph(format!("subgraph: node `{id}` has no process_id"))
        })?
        .to_string();
    let args = node
        .get("arguments")
        .and_then(|v| v.as_object())
        .ok_or_else(|| {
            ExecError::InvalidGraph(format!(
                "subgraph: node `{id}` has no arguments object"
            ))
        })?;

    // Resolve every argument to a concrete Value first.
    let mut resolved: BTreeMap<String, Value> = BTreeMap::new();
    for (k, v) in args {
        let r = resolve_arg(v, nodes, params, memo, in_progress, depth + 1)?;
        resolved.insert(k.clone(), r);
    }

    // Apply the (small) numeric kernel. For unknown processes, the caller
    // is expected to either pre-validate via eval_apply's per-pixel path
    // or extend this dispatch — keeping the kernel small avoids
    // ballooning duplicated logic with eval_apply.rs's own kernel.
    let value = apply_kernel(&pid, &resolved)?;
    in_progress.pop();
    memo.insert(id.to_string(), value.clone());
    Ok(value)
}

#[allow(dead_code)]
fn resolve_arg(
    v: &Value,
    nodes: &Map<String, Value>,
    params: &BTreeMap<String, Value>,
    memo: &mut std::collections::HashMap<String, Value>,
    in_progress: &mut Vec<String>,
    depth: usize,
) -> SubGraphResult {
    if depth > MAX_SUBGRAPH_DEPTH {
        return Err(ExecError::InvalidGraph(format!(
            "subgraph: argument/from_node recursion exceeded depth limit ({MAX_SUBGRAPH_DEPTH})"
        )));
    }
    if let Some(obj) = v.as_object() {
        // `from_parameter` → inner-namespace binding.
        if let Some(Value::String(p)) = obj.get("from_parameter") {
            return params.get(p).cloned().ok_or_else(|| {
                ExecError::InvalidGraph(format!(
                    "subgraph: unbound parameter `{p}` (bindings: {:?})",
                    params.keys().collect::<Vec<_>>()
                ))
            });
        }
        // `from_node` → recurse into the named node.
        if let Some(Value::String(target)) = obj.get("from_node") {
            return eval_node_value(target, nodes, params, memo, in_progress, depth + 1);
        }
    }
    // Literal scalar / array / object → pass through.
    Ok(v.clone())
}

/// Minimal numeric kernel for the default evaluator: just enough to
/// support the openEO statistical reducers when wrapped as a sub-graph
/// (mean of an f64 array, count, etc) so the trait has a working
/// canonical impl beyond unit tests. The live per-pixel scalar kernel is
/// `apply_pure_numeric_op` above — overlap is intentional and small
/// (under a dozen processes).
#[allow(dead_code)]
fn apply_kernel(pid: &str, args: &BTreeMap<String, Value>) -> SubGraphResult {
    let data_arr = || -> Result<Vec<f64>, ExecError> {
        let d = args.get("data").ok_or_else(|| {
            ExecError::InvalidGraph(format!("subgraph: `{pid}` needs `data`"))
        })?;
        let arr = d.as_array().ok_or_else(|| {
            ExecError::InvalidGraph(format!(
                "subgraph: `{pid}.data` expected array, got {d}"
            ))
        })?;
        arr.iter()
            .map(|v| {
                v.as_f64().ok_or_else(|| {
                    ExecError::InvalidGraph(format!(
                        "subgraph: `{pid}.data` element not numeric: {v}"
                    ))
                })
            })
            .collect()
    };
    Ok(match pid {
        "mean" => {
            let xs = data_arr()?;
            if xs.is_empty() {
                return Err(ExecError::InvalidGraph("subgraph: mean of empty array".into()));
            }
            let s: f64 = xs.iter().sum();
            Value::from(s / xs.len() as f64)
        }
        "sum" => {
            let xs = data_arr()?;
            Value::from(xs.iter().sum::<f64>())
        }
        "min" => {
            let xs = data_arr()?;
            if xs.is_empty() {
                return Err(ExecError::InvalidGraph("subgraph: min of empty array".into()));
            }
            Value::from(xs.iter().copied().fold(f64::INFINITY, f64::min))
        }
        "max" => {
            let xs = data_arr()?;
            if xs.is_empty() {
                return Err(ExecError::InvalidGraph("subgraph: max of empty array".into()));
            }
            Value::from(xs.iter().copied().fold(f64::NEG_INFINITY, f64::max))
        }
        "count" => {
            let xs = data_arr()?;
            Value::from(xs.len() as f64)
        }
        other => {
            return Err(ExecError::InvalidGraph(format!(
                "subgraph: unsupported process `{other}` in DefaultSubGraphEvaluator \
                 (this kernel covers reducer-style processes; per-pixel arithmetic \
                 lives in apply_pure_numeric_op above)"
            )));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ---------- require_subgraph ----------

    #[test]
    fn require_subgraph_returns_inner_graph_on_valid() {
        let v = json!({
            "process_graph": {
                "m": {
                    "process_id": "mean",
                    "arguments": {"data": {"from_parameter": "data"}},
                    "result": true
                }
            }
        });
        let pg = require_subgraph(&v, "reducer").expect("valid sub-graph");
        assert_eq!(pg.len(), 1);
        assert!(pg.contains_key("m"));
    }

    #[test]
    fn require_subgraph_errors_on_missing_process_graph() {
        let v = json!({"other": "stuff"});
        let r = require_subgraph(&v, "reducer");
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))), "got {r:?}");
    }

    #[test]
    fn require_subgraph_error_message_includes_field_name() {
        let v = json!({"other": "stuff"});
        let r = require_subgraph(&v, "myCallback");
        match r {
            Err(ExecError::InvalidGraph(m)) => {
                assert!(m.contains("myCallback"), "expected field name in error, got `{m}`");
            }
            other => panic!("expected InvalidGraph, got {other:?}"),
        }
    }

    #[test]
    fn require_subgraph_errors_on_empty_process_graph() {
        let v = json!({"process_graph": {}});
        let r = require_subgraph(&v, "reducer");
        match r {
            Err(ExecError::InvalidGraph(m)) => {
                assert!(m.contains("empty"), "expected `empty` in error, got `{m}`");
            }
            other => panic!("expected InvalidGraph, got {other:?}"),
        }
    }

    // ---------- find_unique_result_node ----------

    #[test]
    fn find_unique_result_node_returns_the_one_marked_node() {
        let v = json!({
            "process_graph": {
                "a": {"process_id": "load", "arguments": {}},
                "b": {"process_id": "mean", "arguments": {}, "result": true}
            }
        });
        let pg = require_subgraph(&v, "r").expect("valid");
        let (id, node) = find_unique_result_node(pg, "r").expect("unique result");
        assert_eq!(id, "b");
        assert_eq!(node.get("process_id").and_then(|v| v.as_str()), Some("mean"));
    }

    #[test]
    fn find_unique_result_node_rejects_zero_results() {
        let v = json!({
            "process_graph": {"a": {"process_id": "mean", "arguments": {}}}
        });
        let pg = require_subgraph(&v, "r").expect("valid");
        let r = find_unique_result_node(pg, "r");
        match r {
            Err(ExecError::InvalidGraph(m)) => {
                assert!(m.contains("no `result: true`"), "got `{m}`");
            }
            other => panic!("expected InvalidGraph, got {other:?}"),
        }
    }

    #[test]
    fn find_unique_result_node_rejects_multiple_results() {
        let v = json!({
            "process_graph": {
                "a": {"process_id": "mean", "arguments": {}, "result": true},
                "b": {"process_id": "min", "arguments": {}, "result": true}
            }
        });
        let pg = require_subgraph(&v, "r").expect("valid");
        let r = find_unique_result_node(pg, "r");
        match r {
            Err(ExecError::InvalidGraph(m)) => {
                assert!(m.contains("multiple"), "got `{m}`");
            }
            other => panic!("expected InvalidGraph, got {other:?}"),
        }
    }

    // ---------- result_process_id ----------

    #[test]
    fn result_process_id_pulls_the_string() {
        let n = json!({"process_id": "mean", "arguments": {}, "result": true});
        assert_eq!(result_process_id(&n, "r").expect("ok"), "mean");
    }

    #[test]
    fn result_process_id_rejects_missing_field() {
        let n = json!({"arguments": {}, "result": true});
        let r = result_process_id(&n, "myField");
        match r {
            Err(ExecError::InvalidGraph(m)) => {
                assert!(m.contains("myField"), "expected field name, got `{m}`");
                assert!(m.contains("process_id"), "expected mention of process_id, got `{m}`");
            }
            other => panic!("expected InvalidGraph, got {other:?}"),
        }
    }

    // ---------- DefaultSubGraphEvaluator ----------

    #[test]
    fn default_evaluator_runs_mean_reducer() {
        // Wrapped envelope shape (what reducer parsers see).
        let pg = json!({
            "process_graph": {
                "m": {
                    "process_id": "mean",
                    "arguments": {"data": {"from_parameter": "data"}},
                    "result": true
                }
            }
        });
        let mut params = BTreeMap::new();
        params.insert("data".into(), json!([1.0, 2.0, 3.0]));
        let out = DefaultSubGraphEvaluator
            .evaluate_subgraph(&pg, params)
            .expect("eval");
        assert!((out.as_f64().expect("numeric") - 2.0).abs() < 1e-9);
    }

    #[test]
    fn default_evaluator_accepts_bare_node_map() {
        // Bare inner-node map (legacy shape eval_apply uses internally).
        let pg = json!({
            "s": {
                "process_id": "sum",
                "arguments": {"data": {"from_parameter": "data"}},
                "result": true
            }
        });
        let mut params = BTreeMap::new();
        params.insert("data".into(), json!([10.0, 20.0]));
        let out = DefaultSubGraphEvaluator
            .evaluate_subgraph(&pg, params)
            .expect("eval");
        assert!((out.as_f64().expect("numeric") - 30.0).abs() < 1e-9);
    }

    #[test]
    fn default_evaluator_rejects_missing_subgraph() {
        let pg = json!({"not_a_graph": "x"});
        // Bare map without process_id field → eval will fail when it tries
        // to find a result node.
        let r = DefaultSubGraphEvaluator
            .evaluate_subgraph(&pg, BTreeMap::new());
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))), "got {r:?}");
    }

    #[test]
    fn default_evaluator_propagates_unbound_parameter() {
        let pg = json!({
            "process_graph": {
                "m": {
                    "process_id": "mean",
                    "arguments": {"data": {"from_parameter": "data"}},
                    "result": true
                }
            }
        });
        let r = DefaultSubGraphEvaluator.evaluate_subgraph(&pg, BTreeMap::new());
        match r {
            Err(ExecError::InvalidGraph(m)) => {
                assert!(m.contains("unbound"), "expected `unbound`, got `{m}`");
            }
            other => panic!("expected InvalidGraph, got {other:?}"),
        }
    }

    // ---------- P0-3 invariant guard ----------
    //
    // Confirms this module operates only on the inner sub-graph and
    // never tries to evaluate the outer-graph world. The outer-walker
    // short-circuit at `process_graph` keys lives in
    // `process_graph.rs::collect_in_value` and is unchanged by this
    // refactor; here we only confirm the inner walker treats the
    // sub-graph's `from_parameter` namespace as isolated from any outer
    // `from_node` (i.e. resolving an inner `from_parameter` does not
    // consult any outer memo).
    #[test]
    fn evaluator_respects_inner_namespace_isolation() {
        // Inner graph references parameter `data` — bindings only contain
        // `data` (no outer `from_node` IDs). The evaluator must NOT try to
        // walk outside this scope.
        let pg = json!({
            "process_graph": {
                "m": {
                    "process_id": "sum",
                    "arguments": {"data": {"from_parameter": "data"}},
                    "result": true
                }
            }
        });
        let mut params = BTreeMap::new();
        params.insert("data".into(), json!([5.0, 5.0]));
        let out = DefaultSubGraphEvaluator
            .evaluate_subgraph(&pg, params)
            .expect("eval");
        assert!((out.as_f64().expect("numeric") - 10.0).abs() < 1e-9);
    }

    // ---------- L1: per-sub-graph depth guard ----------

    /// Build a chain of `n` `count` nodes where each consumes the next
    /// via `{from_node: …}`. `n0` is the result; the deepest reads a
    /// literal data array. Past N>=2 the `count`-of-`count` type
    /// mismatch will surface — these tests only care whether the
    /// **depth guard** is the failure mode (or isn't).
    fn build_from_node_chain(n: usize) -> Value {
        let mut graph = serde_json::Map::new();
        for i in 0..n {
            let id = format!("n{i}");
            let is_first = i == 0;
            let arg = if i + 1 < n {
                json!({ "from_node": format!("n{}", i + 1) })
            } else {
                json!([1.0, 2.0, 3.0])
            };
            let node = json!({
                "process_id": "count",
                "arguments": { "data": arg },
                "result": is_first,
            });
            graph.insert(id, node);
        }
        json!({ "process_graph": graph })
    }

    fn err_message(r: &SubGraphResult) -> Option<&str> {
        match r {
            Err(ExecError::InvalidGraph(m)) => Some(m.as_str()),
            _ => None,
        }
    }

    #[test]
    fn subgraph_evaluator_accepts_chain_within_depth_limit() {
        // A short from_node chain (well under MAX_SUBGRAPH_DEPTH) must
        // NOT trip the depth guard. The kernel itself may complain about
        // count-of-count type mismatch — that's fine; we only assert the
        // failure mode is *not* depth-exceeded.
        let pg = build_from_node_chain(8);
        let r = DefaultSubGraphEvaluator.evaluate_subgraph(&pg, BTreeMap::new());
        if let Some(m) = err_message(&r) {
            assert!(
                !m.contains("recursion exceeded depth limit"),
                "short chain must not trip depth guard, got `{m}`"
            );
        }
    }

    #[test]
    fn subgraph_evaluator_rejects_chain_past_depth_limit() {
        // Two recursion levels per chain link (eval_node_value →
        // resolve_arg → eval_node_value). A chain comfortably past the
        // cap guarantees the guard fires before any kernel mismatch.
        let pg = build_from_node_chain(MAX_SUBGRAPH_DEPTH * 2 + 4);
        let r = DefaultSubGraphEvaluator.evaluate_subgraph(&pg, BTreeMap::new());
        match r {
            Err(ExecError::InvalidGraph(m)) => {
                assert!(
                    m.contains("recursion exceeded depth limit"),
                    "expected depth-limit error, got `{m}`"
                );
                assert!(
                    m.contains(&MAX_SUBGRAPH_DEPTH.to_string()),
                    "error must mention the cap, got `{m}`"
                );
            }
            other => panic!("expected InvalidGraph depth-exceeded, got {other:?}"),
        }
    }

    #[test]
    fn subgraph_evaluator_depth_budget_resets_per_evaluate_entry() {
        // **Invariant**: every `evaluate_subgraph` entry restarts its
        // depth counter from 0 — outer-walker budget MUST NOT bleed in,
        // and consecutive sub-graph entries MUST NOT accumulate. Calling
        // the evaluator twice with the same short chain must not produce
        // a depth-exceeded error on either pass; if the counter were
        // sticky the second call would fail.
        let pg = build_from_node_chain(4);
        let r1 = DefaultSubGraphEvaluator.evaluate_subgraph(&pg, BTreeMap::new());
        let r2 = DefaultSubGraphEvaluator.evaluate_subgraph(&pg, BTreeMap::new());
        for (label, r) in [("first", &r1), ("second", &r2)] {
            if let Some(m) = err_message(r) {
                assert!(
                    !m.contains("recursion exceeded depth limit"),
                    "{label} eval must not trip depth guard, got `{m}`"
                );
            }
        }
    }

    // ---------- eval_apply_subgraph (moved with the interpreter) ----------

    #[test]
    fn eval_apply_subgraph_constant_returns_value() {
        // add(x, 0) → returns x
        let pg = json!({
            "c": {
                "process_id": "add",
                "arguments": { "x": { "from_parameter": "x" }, "y": 0 },
                "result": true
            }
        });
        let r = eval_apply_subgraph(&pg, 5.0).unwrap();
        assert!((r - 5.0).abs() < 1e-9);
    }

    #[test]
    fn eval_apply_subgraph_add_then_multiply_topo_order() {
        // add(x, 1) → multiply(result, 2) on x=3.0 should yield 8.0
        let pg = json!({
            "a": {
                "process_id": "add",
                "arguments": { "x": { "from_parameter": "x" }, "y": 1 }
            },
            "m": {
                "process_id": "multiply",
                "arguments": { "x": { "from_node": "a" }, "y": 2 },
                "result": true
            }
        });
        let r = eval_apply_subgraph(&pg, 3.0).unwrap();
        assert!((r - 8.0).abs() < 1e-9, "got {r}");
    }

    #[test]
    fn eval_apply_subgraph_clip_negative_to_zero() {
        // max([x, 0]) is the canonical "clip negative NDVI to 0" recipe.
        let pg = json!({
            "max_zero": {
                "process_id": "max",
                "arguments": { "data": [{ "from_parameter": "x" }, 0] },
                "result": true
            }
        });
        assert!((eval_apply_subgraph(&pg, -0.5).unwrap() - 0.0).abs() < 1e-9);
        assert!((eval_apply_subgraph(&pg, 0.7).unwrap() - 0.7).abs() < 1e-9);
    }

    #[test]
    fn eval_apply_subgraph_eq_threshold() {
        let pg = json!({
            "e": {
                "process_id": "eq",
                "arguments": { "data": [{ "from_parameter": "x" }, 5] },
                "result": true
            }
        });
        assert!((eval_apply_subgraph(&pg, 5.0).unwrap() - 1.0).abs() < 1e-9);
        assert!((eval_apply_subgraph(&pg, 4.0).unwrap() - 0.0).abs() < 1e-9);
    }

    #[test]
    fn eval_apply_subgraph_rejects_unknown_process() {
        let pg = json!({
            "u": {
                "process_id": "magic",
                "arguments": { "x": { "from_parameter": "x" } },
                "result": true
            }
        });
        let r = eval_apply_subgraph(&pg, 1.0);
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))), "got {r:?}");
        if let Err(ExecError::InvalidGraph(m)) = r {
            assert!(m.contains("magic"), "expected mention of bad process_id, got `{m}`");
        }
    }

    #[test]
    fn eval_apply_subgraph_rejects_missing_result_node() {
        let pg = json!({
            "n": {
                "process_id": "add",
                "arguments": { "x": { "from_parameter": "x" }, "y": 1 }
                // no result: true
            }
        });
        let r = eval_apply_subgraph(&pg, 0.0);
        assert!(matches!(r, Err(ExecError::InvalidGraph(_))), "got {r:?}");
    }

    #[test]
    fn eval_apply_subgraph_handles_data_array_arg() {
        // add(data=[3, 4]) → 7
        let pg = json!({
            "a": {
                "process_id": "add",
                "arguments": { "data": [3, 4] },
                "result": true
            }
        });
        let r = eval_apply_subgraph(&pg, 0.0).unwrap();
        assert!((r - 7.0).abs() < 1e-9, "got {r}");
    }

    #[test]
    fn eval_apply_subgraph_divide_by_zero_is_per_pixel_error() {
        // B4: divide-by-zero is a per-pixel arithmetic error (PerPixelComputation),
        // NOT a structural InvalidGraph error. The per-pixel loop swallows the
        // former and writes NA; the latter propagates.
        let pg = json!({
            "d": {
                "process_id": "divide",
                "arguments": { "x": { "from_parameter": "x" }, "y": 0 },
                "result": true
            }
        });
        let r = eval_apply_subgraph(&pg, 5.0);
        assert!(matches!(r, Err(ExecError::PerPixelComputation(_))), "got {r:?}");
    }

    #[test]
    fn eval_apply_subgraph_boolean_not() {
        let pg = json!({
            "n": {
                "process_id": "not",
                "arguments": { "x": { "from_parameter": "x" } },
                "result": true
            }
        });
        assert!((eval_apply_subgraph(&pg, 0.0).unwrap() - 1.0).abs() < 1e-9);
        assert!((eval_apply_subgraph(&pg, 1.0).unwrap() - 0.0).abs() < 1e-9);
    }

    // ---------- B4: unknown sub-process must error, not silently NA ----------

    #[test]
    fn eval_apply_subgraph_divide_by_zero_is_per_pixel_error_not_structural() {
        // B4: divide-by-zero is a per-pixel arithmetic error — the worker
        // swallows it and writes NA. It MUST be the PerPixelComputation
        // variant so the worker can distinguish it from structural errors.
        let pg = json!({
            "d": {
                "process_id": "divide",
                "arguments": { "x": { "from_parameter": "x" }, "y": 0 },
                "result": true
            }
        });
        let r = eval_apply_subgraph(&pg, 5.0);
        match r {
            Err(ExecError::PerPixelComputation(m)) => {
                assert!(m.contains("divide"), "msg should mention divide, got: {m}");
            }
            other => panic!("expected PerPixelComputation, got {other:?}"),
        }
    }

    #[test]
    fn eval_apply_subgraph_supports_extended_math_set() {
        // M1: these processes were previously rejected inside `apply` even
        // though they're registered at top level. Lock them in.
        // normalized_difference(x=8, y=4) over pixel x=8 with y literal 4.
        let nd = json!({
            "n": { "process_id": "normalized_difference",
                   "arguments": { "x": { "from_parameter": "x" }, "y": 4 }, "result": true }
        });
        assert!((eval_apply_subgraph(&nd, 8.0).unwrap() - (4.0/12.0)).abs() < 1e-6);
        // arctan(1) = pi/4.
        let at = json!({ "a": { "process_id": "arctan",
            "arguments": { "x": { "from_parameter": "x" } }, "result": true } });
        assert!((eval_apply_subgraph(&at, 1.0).unwrap() - std::f64::consts::FRAC_PI_4).abs() < 1e-6);
        // floor(2.9) = 2.
        let fl = json!({ "f": { "process_id": "floor",
            "arguments": { "x": { "from_parameter": "x" } }, "result": true } });
        assert!((eval_apply_subgraph(&fl, 2.9).unwrap() - 2.0).abs() < 1e-9);
        // mod(7, 3) = 1 ; mod sign follows divisor.
        let md = json!({ "m": { "process_id": "mod",
            "arguments": { "x": { "from_parameter": "x" }, "y": 3 }, "result": true } });
        assert!((eval_apply_subgraph(&md, 7.0).unwrap() - 1.0).abs() < 1e-9);
        // between(5, 0, 10) = 1.
        let bt = json!({ "b": { "process_id": "between",
            "arguments": { "x": { "from_parameter": "x" }, "min": 0, "max": 10 }, "result": true } });
        assert!((eval_apply_subgraph(&bt, 5.0).unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn eval_apply_subgraph_binds_nonstandard_parameter_name() {
        // L1: a callback declaring a non-`x` parameter still binds the pixel.
        let pg = json!({
            "a": { "process_id": "add",
                   "arguments": { "x": { "from_parameter": "value" }, "y": 1 }, "result": true }
        });
        assert!((eval_apply_subgraph(&pg, 4.0).unwrap() - 5.0).abs() < 1e-9);
    }

    #[test]
    fn eval_apply_subgraph_clip_clamps_three_arg() {
        let pg = json!({
            "c": {
                "process_id": "clip",
                "arguments": {
                    "x": { "from_parameter": "x" },
                    "min": 0.0, "max": 1.0
                },
                "result": true
            }
        });
        assert!((eval_apply_subgraph(&pg, -0.3).unwrap() - 0.0).abs() < 1e-9);
        assert!((eval_apply_subgraph(&pg, 0.5).unwrap() - 0.5).abs() < 1e-9);
        assert!((eval_apply_subgraph(&pg, 1.5).unwrap() - 1.0).abs() < 1e-9);
    }
}
