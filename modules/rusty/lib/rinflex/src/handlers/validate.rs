//! # Validator
//!
//! Records the values seen by the OC endpoints during the final
//! validation phase of rinflex.
//!
//! An OC endpoint is an event *instance*: the `cnt`-th occurrence of
//! an event (as identified by [`crate::Event::equals`]). For every
//! run, the handler records the memory value right before that
//! instance executes, and the value it leaves behind if it writes.
//!
//! This is purely auxiliary annotation. It is *not* part of event
//! identity: nothing here feeds into [`crate::Event`], [`crate::Eff`]
//! or the event cores.
//!
//! The handler is disabled by default and is only switched on by the
//! CLI (through the config record) while validating the final OCs.

use lotto::base::TaskId;
use lotto::brokers::statemgr::*;
use lotto::log::*;
use lotto::sync::HandlerWrapper;
use lotto::Stateful;
#[cfg(feature = "runtime")]
use lotto::{base::CapturePoint, collections::FxHashMap, raw};

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "runtime")]
use crate::handlers::{event, stacktrace};
#[cfg(feature = "runtime")]
use crate::memory_access::ModifyKind;
use crate::{ConstraintSet, Event, StackTrace, Transition};

pub static HANDLER: HandlerWrapper<Validator> = HandlerWrapper::new(|| Validator {
    cfg: Config {
        enabled: AtomicBool::new(false),
        endpoints: Vec::new(),
    },
    fin: Final::default(),
    #[cfg(feature = "runtime")]
    pending_write: FxHashMap::default(),
});

#[derive(Stateful)]
pub struct Validator {
    #[config]
    pub cfg: Config,
    #[result]
    pub fin: Final,

    /// Plain writes whose new value is read at the task's next capture:
    /// task -> (hit index, address, size).
    #[cfg(feature = "runtime")]
    pending_write: FxHashMap<TaskId, (usize, usize, usize)>,
}

/// Where a task was when the run ended.
#[derive(Encode, Decode, Debug, Clone)]
pub struct TaskLocation {
    pub t: Transition,
    pub stacktrace: StackTrace,
}

/// One endpoint instance executed in a run.
#[derive(Encode, Decode, Debug, Clone)]
pub struct Hit {
    /// Index into [`Config::endpoints`].
    pub endpoint: u32,
    /// Clock at which the instance executed (resumed).
    pub clk: u64,
    /// Value in memory right before the access (the value read).
    pub old: u64,
    /// Value in memory after the access, if it writes.
    pub new: Option<u64>,
    /// Accessed address (only meaningful within the run).
    pub addr: u64,
    /// What the accessed address belongs to.
    pub var: Var,
}

/// The storage an accessed address belongs to.
#[derive(Encode, Decode, Debug, Clone)]
pub enum Var {
    /// Static storage of a loaded object: (object path, address
    /// relative to its load base, as in its symbol table).
    Static { object: String, offset: u64 },
    /// The accessing task's own stack (a local variable).
    Stack,
    /// Anything else (typically heap).
    Other,
}

#[cfg(feature = "runtime")]
impl lotto::engine::handler::Handler for Validator {
    fn handle(&mut self, ctx: &CapturePoint, _e: &mut raw::event_t) {
        if !self.cfg.enabled.load(Ordering::Relaxed) {
            return;
        }
        if ctx.type_id != 0 {
            // Kept eagerly: FINAL's size is computed before any
            // before-marshal hook could fill it in.
            let id = TaskId(ctx.id);
            let loc = TaskLocation {
                t: Transition::new(ctx),
                stacktrace: stacktrace::get_task_stacktrace(id).unwrap_or_default(),
            };
            self.fin.last.insert(id, loc);
        }
        if self.pending_write.is_empty() {
            return;
        }
        // The task's previous plain write has completed by now.
        if let Some((i, addr, size)) = self.pending_write.remove(&TaskId(ctx.id)) {
            self.fin.hits[i].new = Some(unsafe { crate::sized_read(addr as u64, size) });
        }
    }

    // Runs after the event handler's posthandle (registration order),
    // so the task's event already carries its final `cnt` and effect.
    fn posthandle(&mut self, ctx: &CapturePoint) {
        if ctx.type_id == 0 || !self.cfg.enabled.load(Ordering::Relaxed) {
            return;
        }
        let id = TaskId(ctx.id);
        let Some(ev) = event::get_event(id) else {
            return;
        };
        let Some(ep) = self
            .cfg
            .endpoints
            .iter()
            .position(|ep| ep.t == ev.t && ep.cnt == ev.cnt && ep.equals(&ev))
        else {
            return;
        };
        let Some((addr, size)) = access_of(ctx) else {
            return;
        };
        // posthandle runs right before the task performs the access,
        // and no other task runs in between.
        let old = unsafe { crate::sized_read(addr as u64, size) };
        let mask = if size == 8 {
            u64::MAX
        } else {
            (1u64 << (8 * size)) - 1
        };
        let mut plain_write = false;
        let new = match ev.m.as_ref().and_then(|m| m.to_modify()).map(|m| &m.kind) {
            Some(ModifyKind::AWrite { value, .. }) => Some(*value & mask),
            Some(ModifyKind::Xchg { value, .. }) => Some(*value & mask),
            Some(ModifyKind::Rmw {
                delta, operator, ..
            }) => Some(crate::eval_rmw(*operator, old, *delta) & mask),
            Some(ModifyKind::Cas { expected, new, .. }) => {
                (old == *expected).then_some(*new & mask)
            }
            Some(ModifyKind::Write) => {
                plain_write = true;
                None
            }
            None => None,
        };
        self.fin.hits.push(Hit {
            endpoint: ep as u32,
            // Execution (resume) clock; `ev.clk` is the capture clock,
            // which is earlier for a task that was held back by an OC.
            clk: unsafe { raw::sequencer_get_clk() },
            old,
            new,
            addr: addr as u64,
            var: var_of(addr),
        });
        if plain_write {
            self.pending_write
                .insert(id, (self.fin.hits.len() - 1, addr, size));
        }
    }
}

/// Classify an address accessed by the current task. Called from the
/// task's own thread, so its stack range is the current thread's.
#[cfg(feature = "runtime")]
fn var_of(addr: usize) -> Var {
    let (lo, hi) = crate::vaddr::get_stack_range();
    if (lo as usize..hi as usize).contains(&addr) {
        return Var::Stack;
    }
    match static_offset(addr) {
        Some((object, offset)) => Var::Static { object, offset },
        None => Var::Other,
    }
}

/// Find the loaded object whose PT_LOAD segments (including .bss)
/// contain `addr`, and return the address relative to its load base.
#[cfg(feature = "runtime")]
fn static_offset(addr: usize) -> Option<(String, u64)> {
    use std::ffi::{c_int, c_void, CStr};
    struct Query {
        addr: usize,
        found: Option<(Option<String>, u64)>,
    }
    unsafe extern "C" fn visit(
        info: *mut libc::dl_phdr_info,
        _size: libc::size_t,
        data: *mut c_void,
    ) -> c_int {
        let q = &mut *(data as *mut Query);
        let info = &*info;
        let base = info.dlpi_addr as usize;
        for i in 0..info.dlpi_phnum as usize {
            let ph = &*info.dlpi_phdr.add(i);
            if ph.p_type != libc::PT_LOAD {
                continue;
            }
            let start = base + ph.p_vaddr as usize;
            if (start..start + ph.p_memsz as usize).contains(&q.addr) {
                let name = (!info.dlpi_name.is_null() && *info.dlpi_name != 0).then(|| {
                    CStr::from_ptr(info.dlpi_name)
                        .to_string_lossy()
                        .into_owned()
                });
                q.found = Some((name, (q.addr - base) as u64));
                return 1;
            }
        }
        0
    }
    let mut q = Query { addr, found: None };
    unsafe { libc::dl_iterate_phdr(Some(visit), &mut q as *mut Query as *mut c_void) };
    let (name, offset) = q.found?;
    // The main executable has an empty name.
    let object = match name {
        Some(name) => name,
        None => std::env::current_exe().ok()?.to_string_lossy().into_owned(),
    };
    Some((object, offset))
}

#[cfg(feature = "runtime")]
fn access_of(ctx: &CapturePoint) -> Option<(usize, usize)> {
    use lotto::engine::handler::{get_addr_from_context, get_size_from_context};
    if !matches!(
        ctx.type_id as u32,
        raw::EVENT_MA_READ
            | raw::EVENT_MA_AREAD
            | raw::EVENT_MA_WRITE
            | raw::EVENT_MA_AWRITE
            | raw::EVENT_MA_RMW
            | raw::EVENT_MA_XCHG
            | raw::EVENT_MA_CMPXCHG
            | raw::EVENT_MA_CMPXCHG_WEAK
    ) {
        return None;
    }
    let addr = usize::from(get_addr_from_context(ctx, 0).ok()?);
    let size = u64::from(get_size_from_context(ctx, 1)) as usize;
    matches!(size, 1 | 2 | 4 | 8).then_some((addr, size))
}

//
// States
//

#[derive(Encode, Decode, Debug)]
pub struct Config {
    pub enabled: AtomicBool,
    /// OC endpoint instances (with absolute `cnt`) to record.
    pub endpoints: Vec<Event>,
}

impl Marshable for Config {
    fn print(&self) {
        info!("enabled = {}", self.enabled.load(Ordering::Relaxed));
        for e in &self.endpoints {
            info!("  endpoint {}", e);
        }
    }
}

#[derive(Encode, Decode, Debug, Default)]
pub struct Final {
    pub hits: Vec<Hit>,
    /// Each task's location at the end of the run.
    pub last: BTreeMap<TaskId, TaskLocation>,
}

impl Marshable for Final {
    fn print(&self) {
        for h in &self.hits {
            info!("  {:?}", h);
        }
    }
}

//
// Registration
//

pub fn register() {
    #[cfg(feature = "runtime")]
    lotto::engine::handler::register(&*HANDLER);
    lotto::brokers::statemgr::register(&*HANDLER);
}

//
// Interfaces for CLI
//

/// The endpoint list the runtime indexes into: every distinct OC
/// source/target instance, in OC order.
pub fn endpoints_of(constraints: &ConstraintSet) -> Vec<Event> {
    let mut eps: Vec<Event> = Vec::new();
    for c in constraints {
        for e in [&c.c.source, &c.c.target] {
            if !eps.iter().any(|x| x.cnt == e.cnt && x.equals(e)) {
                eps.push(e.clone());
            }
        }
    }
    eps
}

/// Enable recording of the endpoints of `constraints` in
/// subsequently generated config records.
pub fn cli_enable(constraints: &ConstraintSet) {
    let cfg = unsafe { HANDLER.config_mut() };
    cfg.endpoints = endpoints_of(constraints);
    cfg.enabled.store(true, Ordering::Relaxed);
}

/// Disable recording in subsequently generated config records.
pub fn cli_disable() {
    let cfg = unsafe { HANDLER.config_mut() };
    cfg.endpoints.clear();
    cfg.enabled.store(false, Ordering::Relaxed);
}

/// Take the hits unmarshalled from the last execution's FINAL record.
pub fn cli_take_hits() -> Vec<Hit> {
    let fin = unsafe { HANDLER.final_mut() };
    std::mem::take(&mut fin.hits)
}

/// Take the task locations unmarshalled from the last execution's
/// FINAL record.
pub fn cli_take_last() -> BTreeMap<TaskId, TaskLocation> {
    let fin = unsafe { HANDLER.final_mut() };
    std::mem::take(&mut fin.last)
}
