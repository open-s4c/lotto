//! # Validation report
//!
//! Aggregates the values seen by OC endpoint instances (see
//! [`crate::handlers::validate`]) across the executions of the final
//! validation phase, and the order in which they executed. These are
//! annotations only; they never take part in event identity.
//!
//! The report is a list of the distinct OC endpoint events, in
//! execution order. For each event it shows its *definitive*
//! predecessors: events that executed before it in every run in which
//! both executed. Orders that held only in some runs are listed
//! separately. The width does not depend on the number of tasks or
//! events.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::handlers::validate::{endpoints_of, Hit, TaskLocation, Var};
use crate::memory_access::MemoryOperationExt;
use crate::report::Instruction;
use crate::{ConstraintSet, Eff, Event};
use lotto::base::StableAddress;

/// Wrap the `after` column after this many entries.
const AFTER_PER_LINE: usize = 3;

#[derive(Debug)]
pub struct ValidationReport {
    pub runs: u64,
    pub fails: u64,
    pub discarded: u64,
    /// Only failing runs were collected (the analysis was interrupted).
    pub failing_only: bool,
    /// Passing runs skipped because of `failing_only`.
    pub ignored_passing: u64,
    /// Validation was stopped by the user before `rounds` runs.
    pub interrupted: bool,
    endpoints: Vec<Event>,
    /// Per endpoint: rendered value -> number of runs, in first-seen order.
    values: Vec<Vec<(String, u64)>>,
    /// Per run, per endpoint: the execution clock, if it executed.
    clks: Vec<Vec<Option<u64>>>,
    /// Failure site -> number of failing runs.
    failure_sites: Vec<(String, u64)>,
    symbols: Symbols,
}

impl ValidationReport {
    pub fn new(constraints: &ConstraintSet) -> Self {
        let endpoints = endpoints_of(constraints);
        let values = vec![Vec::new(); endpoints.len()];
        ValidationReport {
            runs: 0,
            fails: 0,
            discarded: 0,
            failing_only: false,
            ignored_passing: 0,
            interrupted: false,
            endpoints,
            values,
            clks: Vec::new(),
            failure_sites: Vec::new(),
            symbols: Symbols::default(),
        }
    }

    /// Merge the hits of one run.
    ///
    /// Pointer-like values are named `obj#k` by order of first
    /// appearance (clock order) within the run, so names are
    /// comparable across runs even when addresses are not.
    pub fn merge_run(&mut self, mut hits: Vec<Hit>, raw: bool) {
        hits.sort_by_key(|h| h.clk);
        // The endpoint instance executes at most once per run.
        let mut clks = vec![None; self.endpoints.len()];
        hits.retain(|h| {
            let i = h.endpoint as usize;
            if i >= clks.len() || clks[i].is_some() {
                return false;
            }
            clks[i] = Some(h.clk);
            true
        });

        // Pass 1: name pointer-like values in clock order.
        let mut names: HashMap<u64, usize> = HashMap::new();
        for h in &hits {
            for v in std::iter::once(h.old).chain(h.new) {
                if looks_like_pointer(v) {
                    let n = names.len() + 1;
                    names.entry(v).or_insert(n);
                }
            }
        }
        let name = |v: u64| -> String {
            match names.get(&v) {
                Some(k) if raw => format!("obj#{}({:#x})", k, v),
                Some(k) => format!("obj#{}", k),
                None => v.to_string(),
            }
        };

        // Pass 2: render "variable: value".
        for h in &hits {
            let i = h.endpoint as usize;
            let ep = &self.endpoints[i];
            let old = name(h.old);
            let value = match h.new {
                Some(new) => format!("{} → {}", old, name(new)),
                // A plain write whose result was never observed.
                None if ep.is_write() && !ep.is_cas() => format!("{} → ?", old),
                None => old,
            };
            let var = match &h.var {
                Var::Static { object, offset } => self.symbols.symbolize(object, *offset),
                Var::Stack => "(local)".to_string(),
                Var::Other => heap_name(h.addr, &names, raw),
            };
            bump(&mut self.values[i], format!("{}: {}", var, value));
        }
        self.clks.push(clks);
    }

    /// Record where a failing run failed (the terminating task's location).
    pub fn add_failure(&mut self, loc: Option<&TaskLocation>) {
        let site = loc.map_or_else(|| "?".to_string(), failure_site);
        bump(&mut self.failure_sites, site);
    }

    /// Number of runs in which endpoint `i` executed.
    fn seen(&self, i: usize) -> u64 {
        self.clks.iter().filter(|r| r[i].is_some()).count() as u64
    }

    /// Median execution clock of endpoint `i` over the runs that
    /// executed it, and whether it varied.
    fn clock(&self, i: usize) -> Option<(u64, bool)> {
        let mut c: Vec<u64> = self.clks.iter().filter_map(|r| r[i]).collect();
        if c.is_empty() {
            return None;
        }
        c.sort_unstable();
        Some((c[c.len() / 2], c[0] != c[c.len() - 1]))
    }

    /// (#runs where both executed, #runs where `i` executed before `j`).
    fn pair(&self, i: usize, j: usize) -> (u64, u64) {
        let mut both = 0;
        let mut before = 0;
        for r in &self.clks {
            if let (Some(a), Some(b)) = (r[i], r[j]) {
                both += 1;
                if a < b {
                    before += 1;
                }
            }
        }
        (both, before)
    }

    fn endpoint_index(&self, e: &Event) -> Option<usize> {
        self.endpoints
            .iter()
            .position(|x| x.cnt == e.cnt && x.equals(e))
    }

    pub fn print(&self, constraints: &ConstraintSet, verbose: bool) {
        if self.failing_only {
            eprintln!("Analysis interrupted: the OCs may be incomplete.");
            eprintln!(
                "Validation: {} failing runs ({} passing runs ignored, {} discarded){}",
                self.runs,
                self.ignored_passing,
                self.discarded,
                if self.interrupted {
                    ", stopped by user"
                } else {
                    ""
                }
            );
        } else {
            eprintln!(
                "Validation: {} runs ({} failed, {} passed, {} discarded){}",
                self.runs,
                self.fails,
                self.runs - self.fails,
                self.discarded,
                if self.interrupted {
                    ", stopped by user"
                } else {
                    ""
                }
            );
        }
        if !self.failure_sites.is_empty() {
            let mut sites = self.failure_sites.clone();
            sites.sort_by(|a, b| b.1.cmp(&a.1));
            let sites: Vec<String> = if sites.len() == 1 {
                vec![format!("{} (every failing run)", sites[0].0)]
            } else {
                sites.iter().map(|(s, c)| format!("{} ×{}", s, c)).collect()
            };
            eprintln!("Failure site: {}", sites.join(", "));
        }
        eprintln!();
        if self.endpoints.is_empty() {
            eprintln!("No OCs to show.");
            return;
        }

        let n = self.endpoints.len();
        let runs = self.clks.len() as u64;

        // Events in execution order; E-ids follow it.
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|&i| (self.clock(i).map_or(u64::MAX, |c| c.0), i));
        let mut id = vec![0; n];
        for (pos, &i) in order.iter().enumerate() {
            id[i] = pos + 1;
        }

        // OC edges (source, target) -> OC numbers, in constraint-list order.
        let mut oc: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
        let mut virt: HashMap<(usize, usize), bool> = HashMap::new();
        for (k, c) in constraints.iter().enumerate() {
            if let (Some(s), Some(t)) = (
                self.endpoint_index(&c.c.source),
                self.endpoint_index(&c.c.target),
            ) {
                oc.entry((s, t)).or_default().push(k + 1);
                *virt.entry((s, t)).or_default() |= c.virt;
            }
        }

        // Definitive order: i before j in every run where both executed.
        let mut def = vec![vec![false; n]; n];
        let mut varies = Vec::new();
        for i in 0..n {
            for j in 0..n {
                if i == j {
                    continue;
                }
                let (both, before) = self.pair(i, j);
                def[i][j] = both > 0 && before == both;
                if id[i] < id[j] && before > 0 && before < both {
                    varies.push((i, j, before, both));
                }
            }
        }
        // `k` executed in every run in which both `i` and `j` executed,
        // so i→k→j really orders i before j in each of those runs.
        let covers = |k: usize, i: usize, j: usize| {
            self.clks
                .iter()
                .all(|r| r[i].is_none() || r[j].is_none() || r[k].is_some())
        };

        // Direct predecessors: OC edges always; other definitive edges
        // unless implied through an event that executed whenever both
        // ends did.
        let mut after: Vec<Vec<String>> = vec![Vec::new(); n];
        let mut any_virt = false;
        for &j in &order {
            for &i in &order {
                if let Some(ks) = oc.get(&(i, j)) {
                    let ks: Vec<String> = ks.iter().map(|k| k.to_string()).collect();
                    let v = virt[&(i, j)];
                    any_virt |= v;
                    after[j].push(format!(
                        "E{} [OC {}{}]",
                        id[i],
                        ks.join(","),
                        if v { "*" } else { "" }
                    ));
                } else if def[i][j]
                    && !(0..n)
                        .any(|k| k != i && k != j && def[i][k] && def[k][j] && covers(k, i, j))
                {
                    after[j].push(format!("E{}", id[i]));
                }
            }
        }

        let desc: Vec<[String; 4]> = self.endpoints.iter().map(describe).collect();

        const NCOL: usize = 9;
        let mut rows: Vec<[String; NCOL]> = vec![[
            "id".into(),
            "clk".into(),
            "task".into(),
            "event".into(),
            "location".into(),
            "function".into(),
            "value".into(),
            "seen".into(),
            "after".into(),
        ]];
        let mut stacks: Vec<Option<String>> = vec![None];
        let mut any_varying_clk = false;
        let mut any_partial = false;
        for &i in &order {
            let clk = match self.clock(i) {
                Some((clk, v)) => {
                    any_varying_clk |= v;
                    format!("{}{}", if v { "~" } else { "" }, clk)
                }
                None => "-".into(),
            };
            let seen = self.seen(i);
            let seen = if seen == runs {
                String::new()
            } else {
                any_partial = true;
                format!("{}/{}", seen, runs)
            };
            let mut values = self.values[i].clone();
            values.sort_by(|a, b| b.1.cmp(&a.1));
            let multi = values.len() > 1;
            let mut values: Vec<String> = values
                .into_iter()
                .map(|(v, c)| if multi { format!("{} ({})", v, c) } else { v })
                .collect();
            if values.is_empty() {
                values.push("(never executed)".to_string());
            }
            let after: Vec<String> = after[i]
                .chunks(AFTER_PER_LINE)
                .map(|c| c.join(", "))
                .collect();
            let lines = values.len().max(after.len()).max(1);
            for l in 0..lines {
                let first = l == 0;
                let [task, event, loc, func] = if first {
                    desc[i].clone()
                } else {
                    Default::default()
                };
                rows.push([
                    if first {
                        format!("E{}", id[i])
                    } else {
                        String::new()
                    },
                    if first { clk.clone() } else { String::new() },
                    task,
                    event,
                    loc,
                    func,
                    values.get(l).cloned().unwrap_or_default(),
                    if first { seen.clone() } else { String::new() },
                    after.get(l).cloned().unwrap_or_default(),
                ]);
                stacks.push((first && verbose).then(|| self.endpoints[i].stacktrace.to_string()));
            }
        }

        let mut widths = [0usize; NCOL];
        for r in &rows {
            for (w, s) in widths.iter_mut().zip(r.iter()) {
                *w = (*w).max(s.chars().count());
            }
        }
        for (r, stack) in rows.iter().zip(stacks) {
            let mut line = String::new();
            for (col, (s, w)) in r.iter().zip(widths).enumerate() {
                if col == 7 && !any_partial {
                    continue;
                }
                if col == 1 || col == 7 {
                    line.push_str(&format!("{:>w$}  ", s, w = w));
                } else {
                    line.push_str(&format!("{:<w$}  ", s, w = w));
                }
            }
            eprintln!("{}", line.trim_end());
            if let Some(stack) = stack {
                eprintln!("{:w$}stack: {}", "", stack, w = widths[0] + 2);
            }
        }

        if !varies.is_empty() {
            eprintln!();
            eprintln!("Order varies:");
            for (i, j, before, both) in varies {
                eprintln!(
                    "  E{} before E{} in {}/{} runs where both executed",
                    id[i], id[j], before, both
                );
            }
        }

        eprintln!();
        eprintln!("  after    events that executed before this one in every run where both did");
        eprintln!(
            "           (orders implied via an event that ran whenever both did are omitted)"
        );
        eprintln!("  [OC k]   order enforced by OC k in the constraint list above");
        if any_virt {
            eprintln!("  [OC k*]  enforced by a virtual constraint");
        }
        eprintln!(
            "  clk      median execution clock over the runs{}",
            if any_varying_clk {
                "; ~ = varies between runs"
            } else {
                ""
            }
        );
        if any_partial {
            eprintln!("  seen     runs in which the event executed (blank = every run)");
        }
        eprintln!("  #n       the n-th occurrence of the event in its task (the OC instance)");
        eprintln!("  a → b    memory before → after the access; a single value is the value read");
        eprintln!("  obj#k    the k-th distinct pointer-like value seen in a run (clock order)");
    }
}

fn bump(values: &mut Vec<(String, u64)>, v: String) {
    match values.iter_mut().find(|(x, _)| *x == v) {
        Some((_, n)) => *n += 1,
        None => values.push((v, 1)),
    }
}

/// Heuristic: aligned, outside the small-integer range, and within the
/// user half of a 64-bit address space.
fn looks_like_pointer(v: u64) -> bool {
    (0x10000..0x8000_0000_0000).contains(&v) && v % 8 == 0
}

/// [task, event, location, function] of an endpoint.
fn describe(e: &Event) -> [String; 4] {
    let task = format!("T{}", e.t.id);
    let name = e.t.event_name();
    let kind = name.strip_prefix("MA_").unwrap_or(&name);
    let eff = match Eff::from(e.m.as_ref()) {
        Eff::CasSuccess => "(ok)",
        Eff::CasFailure => "(failed)",
        Eff::RmwSame | Eff::XchgSame => "(no-op)",
        _ => "",
    };
    let event = format!("{}{} #{}", kind, eff, e.cnt);

    let (loc, func) = source_of(&e.t.pc);
    [task, event, loc, func]
}

/// (`file:line`, function) of a code address, or (`object+offset`, `?`).
fn source_of(pc: &StableAddress) -> (String, String) {
    let ma = pc.as_map_address();
    let bin = ma.name().to_str().unwrap_or("?").to_string();
    let insn = Instruction {
        path: PathBuf::from(&bin),
        offset: ma.offset(),
    };
    // addr2line prints "func /path/file.c:LINE (discriminator N)".
    let src = insn.display_source().unwrap_or_default();
    let mut words = src.split_whitespace();
    match (words.next(), words.next()) {
        (Some(func), Some(path)) if !path.starts_with("??") => {
            let file = path.rsplit('/').next().unwrap_or(path);
            (file.to_string(), func.to_string())
        }
        _ => {
            let bin = bin.rsplit('/').next().unwrap_or(&bin);
            (format!("{}+{:#x}", bin, ma.offset()), "?".into())
        }
    }
}

/// Code in the C library, the loader, or Lotto itself.
fn is_system_code(pc: &StableAddress) -> bool {
    let ma = pc.as_map_address();
    let name = ma.name().to_str().unwrap_or("");
    let base = name.rsplit('/').next().unwrap_or(name);
    name.is_empty()
        || base.starts_with("liblotto")
        || base.starts_with("libc.")
        || base.starts_with("libc-")
        || base.starts_with("ld-")
        || base.starts_with("libpthread")
        || base.starts_with("libtsan")
}

/// Where the failing task was: its last event, or, if that is inside
/// system code (e.g. `abort()` reached from `assert`), the innermost
/// call site in program code.
fn failure_site(loc: &TaskLocation) -> String {
    if !is_system_code(&loc.t.pc) {
        let (file, _) = source_of(&loc.t.pc);
        return file;
    }
    for frame in loc.stacktrace.0.iter().rev() {
        if !is_system_code(&frame.caller_pc) {
            let (file, _) = source_of(&frame.caller_pc);
            return file;
        }
    }
    "?".into()
}

/// Name a heap address relative to the nearest object pointer seen in
/// the run: `obj#k` or `obj#k+off`.
fn heap_name(addr: u64, names: &HashMap<u64, usize>, raw: bool) -> String {
    const MAX_OBJECT: u64 = 4096;
    let base = names
        .iter()
        .filter(|(&p, _)| p <= addr && addr - p < MAX_OBJECT)
        .max_by_key(|(&p, _)| p);
    match base {
        Some((&p, k)) if p == addr => format!("obj#{}", k),
        Some((&p, k)) => format!("obj#{}+{}", k, addr - p),
        None if raw => format!("heap({:#x})", addr),
        None => "heap".to_string(),
    }
}

/// Data symbols of loaded objects, read with `nm` and cached per object.
#[derive(Debug, Default)]
struct Symbols {
    /// object path -> (start, size, name), sorted by start.
    tables: HashMap<String, Vec<(u64, u64, String)>>,
}

impl Symbols {
    /// `name` or `name+off` for an address relative to the object's
    /// load base; `object+0x..` if no data symbol covers it.
    fn symbolize(&mut self, object: &str, offset: u64) -> String {
        let table = self
            .tables
            .entry(object.to_string())
            .or_insert_with(|| read_data_symbols(object));
        let hit = table
            .iter()
            .filter(|(start, size, _)| *start <= offset && offset < start + (*size).max(1))
            .min_by_key(|(_, size, _)| *size);
        match hit {
            Some((start, _, name)) if *start == offset => name.clone(),
            Some((start, _, name)) => format!("{}+{}", name, offset - start),
            None => {
                let base = object.rsplit('/').next().unwrap_or(object);
                format!("{}+{:#x}", base, offset)
            }
        }
    }
}

fn read_data_symbols(object: &str) -> Vec<(u64, u64, String)> {
    let _no_preload = lotto::base::envvar::EnvScope::unset("LD_PRELOAD");
    let Ok(out) = std::process::Command::new("nm")
        .args(["-S", "--defined-only", object])
        .output()
    else {
        return Vec::new();
    };
    let mut table: Vec<(u64, u64, String)> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let (start, size, kind, name) = match f.as_slice() {
                [start, size, kind, name] => (*start, *size, *kind, *name),
                [start, kind, name] => (*start, "0", *kind, *name),
                _ => return None,
            };
            // Data, BSS, read-only data, small data.
            if !matches!(
                kind,
                "b" | "B" | "d" | "D" | "r" | "R" | "g" | "G" | "s" | "S" | "v" | "V"
            ) {
                return None;
            }
            let start = u64::from_str_radix(start, 16).ok()?;
            let size = u64::from_str_radix(size, 16).ok()?;
            Some((start, size, name.to_string()))
        })
        .collect();
    table.sort();
    table
}
