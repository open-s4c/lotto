use std::path::{Path, PathBuf};

use lotto::base::envvar::EnvScope;
use lotto::base::flags::*;
use lotto::base::Trace;
use lotto::base::{Clock, Record, TaskId, Value};
use lotto::cli::flags::*;
use lotto::cli::prng;
use lotto::engine::flags::*;
use lotto::log::*;
use lotto::owned::Owned;
use lotto::raw;

use crate::error::Error;
use crate::exec::Exec;
use crate::exec::Outcome;
use crate::handlers;
use crate::inflex::always;
use crate::inflex::LogLevel;
use crate::progress::ProgressBar;
use crate::validation::ValidationReport;
use crate::{inflex, trace, Constraint, ConstraintSet, Event, PrimitiveConstraint};

/// A state machine representing the process of Recursive Inflex.
pub struct RecInflex {
    pub input: PathBuf,
    pub output: PathBuf,
    pub rounds: u64,
    pub report_progress: bool,
    pub use_linear_backoff: bool,
    pub next_id: usize,

    //
    // Execution parameters
    //
    pub flags: Owned<Flags>,

    //
    // OC states
    //
    pub constraints: ConstraintSet,

    //
    // Internal
    //
    pub tempdir: PathBuf,
    pub trace_fail: PathBuf,
    pub trace_fail_alt: PathBuf,
    pub trace_success: PathBuf,
    pub trace_temp: PathBuf,

    //
    // debug
    //
    pub log_level: LogLevel,
    pub log_file: PathBuf,
}

impl RecInflex {
    pub fn new_with_flags(flags: &Flags) -> RecInflex {
        let input = flags.get_path_buf(&FLAG_INPUT);
        let output = flags.get_path_buf(&FLAG_OUTPUT);
        let tempdir = flags.get_path_buf(&FLAG_TEMPORARY_DIRECTORY);
        let log_file = tempdir.join("rinflex.log");
        let trace_fail = tempdir.join("rinflex.fail.trace");
        let trace_fail_alt = tempdir.join("rinflex.fail_alt.trace");
        let trace_success = tempdir.join("rinflex.success.trace");
        let trace_temp = tempdir.join("rinflex.temp.trace");
        let trace = Trace::load_file(&input);
        trace.save(&trace_fail);
        RecInflex {
            input,
            output,
            rounds: flags.get_uval(&FLAG_ROUNDS),
            report_progress: true,
            use_linear_backoff: true,
            flags: flags.to_owned(),
            constraints: Vec::new(),
            tempdir,
            trace_fail,
            trace_fail_alt,
            trace_success,
            trace_temp,
            next_id: 0,
            log_level: LogLevel::from_verbose_count(flags.get_uval(&FLAG_VERBOSE)),
            log_file,
        }
    }

    pub fn set_logger(&self) -> [EnvScope; 2] {
        let log_level = EnvScope::new("LOTTO_LOGGER_LEVEL", self.log_level.for_sut_log().to_str());
        let log_file = EnvScope::new("LOTTO_LOGGER_FILE", &self.log_file);
        [log_level, log_file]
    }

    /// Check if the loop should terminate.
    pub fn should_terminate(&self) -> Result<bool, Error> {
        let with_oc = self.attach_constraints_to_trace(&self.trace_fail, 0, &self.constraints)?;
        let _replay = EnvScope::new("LOTTO_REPLAY", &with_oc);
        let _record = EnvScope::new("LOTTO_RECORD", &self.trace_temp);
        let _logger = self.set_logger();
        let mut flags = self.flags.clone();
        flags.set_by_opt(&FLAG_REPLAY_GOAL, Value::U64(0));
        let mut bar = ProgressBar::new(self.report_progress, "HALT", self.rounds);
        crate::inflex::always(self.rounds, || {
            let outcome = loop {
                flags.set_by_opt(&flag_seed(), Value::U64(prng::next()));
                let mut exec = Exec::new(&with_oc, &self.trace_temp, &flags, &self.log_file);
                if let Some(outcome) = exec.run()? {
                    break outcome;
                } else {
                    bar.tick_invalid();
                }
            };
            bar.tick_valid();
            Ok(outcome.is_fail())
        })
    }

    /// Final validation: run the current OCs `rounds` times from
    /// scratch and record, for every memory access that is an OC
    /// source or target instance, the values it saw. Values are
    /// annotations only (not event identity).
    ///
    /// With `failing_only` (the analysis was interrupted, so the OCs
    /// may not force the failure), passing runs are ignored and the
    /// phase collects `rounds` failing runs instead.
    ///
    /// A Ctrl-C during validation stops it and returns what was
    /// collected so far.
    pub fn validate(&self, failing_only: bool) -> Result<ValidationReport, Error> {
        handlers::validate::cli_enable(&self.constraints);
        crate::interrupt::arm();
        let result = self.validate_inner(failing_only);
        handlers::validate::cli_disable();
        handlers::order_enforcer::cli_set_constraints(self.constraints.clone());
        result
    }

    fn validate_inner(&self, failing_only: bool) -> Result<ValidationReport, Error> {
        // The config record attached here carries `enabled = true`.
        let with_oc = self.attach_constraints_to_trace(&self.trace_fail, 0, &self.constraints)?;
        let _replay = EnvScope::new("LOTTO_REPLAY", &with_oc);
        let _record = EnvScope::new("LOTTO_RECORD", &self.trace_temp);
        let _logger = self.set_logger();
        let mut flags = self.flags.clone();
        flags.set_by_opt(&FLAG_REPLAY_GOAL, Value::U64(0));
        let mut bar = ProgressBar::new(self.report_progress, "VALIDATE", self.rounds);
        let mut report = ValidationReport::new(&self.constraints);
        report.failing_only = failing_only;
        let raw_values = self.flags.get_uval(&FLAG_VERBOSE) > 0;
        let max_attempts = self.rounds.saturating_mul(10).max(1);
        while report.runs < self.rounds {
            let attempts = report.runs + report.ignored_passing + report.discarded;
            if attempts >= max_attempts {
                warn!(
                    "validation: only {} of {} runs after {} attempts",
                    report.runs, self.rounds, attempts
                );
                break;
            }
            flags.set_by_opt(&flag_seed(), Value::U64(prng::next()));
            let _ = handlers::validate::cli_take_hits();
            let _ = handlers::validate::cli_take_last();
            let mut exec = Exec::new(&with_oc, &self.trace_temp, &flags, &self.log_file);
            let outcome = match exec.run() {
                Ok(outcome) => outcome,
                Err(Error::Interrupted) => {
                    report.interrupted = true;
                    break;
                }
                Err(e) => return Err(e),
            };
            match outcome {
                Some(outcome) if failing_only && outcome.is_success() => {
                    bar.tick_invalid();
                    report.ignored_passing += 1;
                }
                Some(outcome) => {
                    bar.tick_valid();
                    report.runs += 1;
                    let last = handlers::validate::cli_take_last();
                    if outcome.is_fail() {
                        report.fails += 1;
                        // The EXIT record names the task that ended the run.
                        let failing = Trace::load_file(&self.trace_temp).last().map(|r| r.id);
                        let loc = failing.and_then(|id| last.get(&TaskId(id)));
                        report.add_failure(loc);
                    }
                    report.merge_run(handlers::validate::cli_take_hits(), raw_values);
                }
                None => {
                    bar.tick_invalid();
                    report.discarded += 1;
                }
            }
        }
        Ok(report)
    }

    /// Prune useless ordering constraints before reporting.
    pub fn prune(&mut self) -> Result<(), Error> {
        if self.constraints.len() <= 1 {
            return Ok(())
        }
        let mut i = 0;
        while i < self.constraints.len() {
            let removed = self.constraints.remove(i);
            let result = self.should_terminate();
            if !matches!(result, Ok(true)) {
                self.constraints.insert(i, removed);
                i += 1;
            }
            handlers::order_enforcer::cli_set_constraints(self.constraints.clone());
            result?;
        }
        Ok(())
    }

    pub fn reset_input(&mut self, replay_goal: Clock) -> Result<(), Error> {
        info!("Resetting input");
        if self.reuse_failure(replay_goal)? {
            info!("Reused failing trace with updated constraints");
            return Ok(());
        }
        info!("Recorded suffix could not be reused; searching for another failure");
        // let f_tid =
        //     trace::get_last_tid(&self.trace_fail).expect("trace_fail should have last record");
        // let filter_match_tid = |output: &Path| Some(f_tid) == trace::get_last_tid(output);
        self.get_trace(
            Outcome::Fail,
            replay_goal,
            &self.trace_fail,
            &self.trace_temp,
            true,
            true,
            |_| true,
            // filter_match_tid,
        )?;
        std::fs::copy(&self.trace_temp, &self.trace_fail).expect("reset input");
        Ok(())
    }

    /// Insert only the Rust configuration, retaining the suffix and its seeds.
    /// A full CONFIG here would reset scheduler/module state during replay.
    fn reuse_failure(&mut self, goal: Clock) -> Result<bool, Error> {
        let input = self.tempdir.join("rinflex.reuse.trace");
        let mut original = Trace::load_file(&self.trace_fail);
        if original.last().is_none_or(|r| goal >= r.clk) {
            return Ok(false);
        }
        let mut suffix = Vec::new();
        while let Some(r) = original.next_any() {
            if r.clk <= goal && r.kind == raw::record::RECORD_CONFIG {
                r.unmarshal();
            }
            if r.clk > goal {
                suffix.push(r.to_owned());
            }
            original.advance();
        }
        // Trace::advance consumes records; reload the prefix before trimming.
        let mut original = Trace::load_file(&self.trace_fail);
        original.trim_to_goal(goal, false);
        handlers::order_enforcer::cli_set_constraints(self.constraints.clone());
        let config = Record::new_config(goal);
        let config = unsafe {
            let ptr = raw::statemgr_config_record_for_slot(
                config.as_ptr(),
                raw::LOTTO_RUSTY_MODULE_SLOT as i32,
            );
            assert!(!ptr.is_null(), "Rust configuration must be registered");
            Owned::<Record>::from_raw(ptr)
        };
        original
            .append(config)
            .expect("append constraint configuration");
        for r in suffix {
            original.append(r).expect("retain recorded suffix");
        }
        original.save(&input);

        let mut flags = self.flags.clone();
        flags.set_by_opt(&FLAG_REPLAY_GOAL, Value::U64(trace::get_last_clk(&input)));
        let _replay = EnvScope::new("LOTTO_REPLAY", &input);
        let _record = EnvScope::new("LOTTO_RECORD", &self.trace_temp);
        let _logger = self.set_logger();
        let result = Exec::new(&input, &self.trace_temp, &flags, &self.log_file).run();
        let all_loaded = self.constraints.iter().all(|c| {
            handlers::order_enforcer::HANDLER
                .fin
                .constraints
                .iter()
                .any(|loaded| loaded.id == c.id)
        });
        // Replay/config inspection mutates CLI globals. Subsequent searches
        // must still attach the complete current constraint set.
        handlers::order_enforcer::cli_set_constraints(self.constraints.clone());
        match result {
            Ok(Some(Outcome::Fail)) if all_loaded => {
                std::fs::copy(&self.trace_temp, &self.trace_fail)?;
                Ok(true)
            }
            Ok(_) => Ok(false),
            Err(Error::LottoError { logs, .. }) => {
                // Enforcing a new order can make a sparse suffix unreplayable.
                // Only replay mismatch is an expected rejection of this attempt.
                if logs
                    .as_deref()
                    .is_some_and(|log| log.contains("Replay mismatch!"))
                {
                    Ok(false)
                } else {
                    Err(Error::LottoError {
                        input,
                        output: self.trace_temp.clone(),
                        logs,
                    })
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Do one iteration of the Recursive Inflex main loop.
    ///
    /// It returns [None] when the analysis should terminate.
    pub fn find_next_pair(&mut self) -> Result<Option<PrimitiveConstraint>, Error> {
        let mut symm_set = Vec::new();
        self.inflex_pair(0, 0, &mut symm_set)
    }

    /// Runs inflex on the current trace_fail.
    fn find_inflex(&mut self, min: Clock) -> Result<Option<(Clock, Clock, Event)>, Error> {
        info!("Finding IP...");
        let mut inflex = inflex::Inflex::new_with_flags_and_input(&self.flags, &self.trace_fail);
        inflex.output = self.trace_temp.clone();
        inflex.min = min;
        inflex.report_progress = self.report_progress;
        inflex.counterexample = Some(self.trace_success.clone());
        let ip = inflex.run_fast()?;
        info!("IP is {}", ip);
        if ip == 0 {
            return Ok(None);
        }
        let (event, delta) = self.event_at_clock(&self.flags, &self.trace_fail, ip, false)?;
        let ip_fixed = ip.wrapping_add_signed(delta as i64).min(ip);
        info!("Source event is\n{}", event.display()?);
        Ok(Some((ip, ip_fixed, event)))
    }

    /// Runs inverseinflex on the current trace_success.
    fn find_inverse_inflex(&mut self, min: Clock) -> Result<Option<(Clock, Clock, Event)>, Error> {
        info!("Finding IIP...");
        let mut inflex = inflex::Inflex::new_with_flags_and_input(&self.flags, &self.trace_success);
        inflex.output = self.trace_temp.clone();
        inflex.report_progress = self.report_progress;
        inflex.min = min;
        std::fs::copy(&self.trace_fail, &self.trace_fail_alt)?;
        inflex.counterexample = Some(self.trace_fail_alt.clone());
        let iip = inflex.run_inverse_fast()?;
        info!("IIP is {}", iip);
        let (event, delta) = self.event_at_clock(&self.flags, &self.trace_success, iip, true)?;
        let iip_fixed = iip.wrapping_add_signed(delta as i64).min(iip);
        info!("Target event is\n{}", event.display()?);
        Ok(Some((iip, iip_fixed, event)))
    }

    /// Check if current set of OCs \/ {pair} is a bug for the prefix trace_fail[:ip-1].
    ///
    /// That is, check if OC \/ {pair} guarantees a failure of the prefix trace_fail[:ip - 1].
    fn sibling_check(&mut self, ip: Clock, pair: &PrimitiveConstraint) -> Result<bool, Error> {
        self.push_virtual_constraint(pair.clone(), true);
        let check_trace =
            self.attach_constraints_to_trace(&self.trace_fail, ip - 1, &self.constraints);
        self.pop_constraint();
        info!("Checking if the pair is a bug for the current set of executions...");
        let check_trace = check_trace?;
        let mut flags = self.flags.to_owned();
        let _replay = EnvScope::new("LOTTO_REPLAY", &check_trace);
        let _record = EnvScope::new("LOTTO_RECORD", &self.trace_temp);
        let _logger = self.set_logger();
        let mut bar = ProgressBar::new(self.report_progress, "correct?", self.rounds);
        always(self.rounds, || {
            let outcome = loop {
                flags.set_by_opt(&flag_seed(), Value::U64(prng::next()));
                let mut exec = Exec::new(&check_trace, &self.trace_temp, &flags, &self.log_file);
                if let Some(outcome) = exec.run()? {
                    break outcome;
                } else {
                    bar.tick_invalid();
                }
            };
            bar.tick_valid();
            Ok(outcome.is_fail())
        })
    }

    /// To discover other IPs, add IIP->IP and find other failures.
    #[allow(dead_code)]
    fn essentiality_witness(
        &mut self,
        ip: Clock,
        pair: &PrimitiveConstraint,
    ) -> Result<Option<PathBuf>, Error> {
        self.push_virtual_constraint(pair.flipped(), false);
        let result = self.get_trace(
            Outcome::Fail,
            ip - 1,
            &self.trace_fail,
            &self.trace_fail_alt,
            false,
            false,
            |_| true,
        );
        self.pop_constraint();
        match result {
            Ok(()) => Ok(Some(self.trace_fail_alt.to_owned())),
            Err(e) => Err(e),
        }
    }

    fn inflex_pair(
        &mut self,
        inflex_min: Clock,
        depth: usize,
        symm_set: &mut Vec<PrimitiveConstraint>,
    ) -> Result<Option<PrimitiveConstraint>, Error> {
        info!(
            "Find next inflex pair, depth={}, inflex_min={}",
            depth, inflex_min
        );

        // Find IP.
        let Some((_ip_orig, ip, source)) = self.find_inflex(inflex_min)? else {
            return Ok(None);
        };

        // Use the adjusted event boundary so exploration does not split an
        // atomic operation between its BEFORE and AFTER hooks.
        let Some((_iip_orig, iip, target)) = self.find_inverse_inflex(ip)? else {
            return Ok(None);
        };

        // OC candidate
        let pair = PrimitiveConstraint {
            source: source.clone(),
            target: target.clone(),
            clk: ip,
        };

        // Primitive checking
        let repeated = symm_set.contains(&pair);
        let same_thread = pair.source.t.id == pair.target.t.id;
        let same_clock = pair.source.clk == pair.target.clk;

        // Sibling check
        let correct = !same_thread &&
            (same_clock || repeated || self.sibling_check(ip, &pair)?);
        if !correct {
            info!("Incorrect");
            std::fs::copy(&self.trace_fail_alt, &self.trace_fail)?;
            if same_clock {
                symm_set.push(pair);
            }
            return self.inflex_pair(iip, depth + 1, symm_set);
        }

        // Essentiality check
        // info!("Essentiality check");
        // let mut num_added_virt_ocs = 0;
        // loop {
        //     let trace_fail_alt = match self.essentiality_witness(ip, &pair) {
        //         Ok(Some(trace_fail_alt)) => trace_fail_alt,
        //         Ok(None) => break,
        //         Err(Error::ExecutionNotFound { valid: 0, .. }) if ip != iip => {
        //             // As a safety net.
        //             info!("inverting candidate is impossible, restarting...");
        //             self.get_trace(
        //                 Outcome::Fail,
        //                 iip - 1,
        //                 &self.trace_success,
        //                 &self.trace_fail,
        //                 true,
        //                 true,
        //                 |_| true,
        //             )?;
        //             return self.inflex_pair(iip, depth + 1, symm_set);
        //         }
        //         Err(Error::ExecutionNotFound { .. }) => break,
        //         Err(e) => return Err(e),
        //     };
        //     let (alt_event, _delta) = self.event_at_clock(&self.flags, &trace_fail_alt, ip)?;
        //     let virt_pair = PrimitiveConstraint {
        //         source: source.clone(),
        //         target: alt_event,
        //         clk: ip - 1,
        //     };
        //     info!("Found an essentiality witness\n{}", virt_pair);
        //     if virt_pair.source.t.id == virt_pair.target.t.id {
        //         println!("invalid essentiality pair!");
        //         println!("current failing trace: {}", self.trace_fail.display());
        //         println!(
        //             "alt fail trace (output of EC): {}",
        //             trace_fail_alt.display()
        //         );
        //         println!("virt_pair is {}", virt_pair);
        //         println!(
        //             "ip = {}, iip = {} (EC replayed up to IP-1={})",
        //             ip,
        //             iip,
        //             ip - 1
        //         );
        //         panic!();
        //     }
        //     self.push_virtual_constraint(virt_pair, true);
        //     num_added_virt_ocs += 1;
        // }
        // info!(
        //     "Essentiality check done; found {} virtual constraints",
        //     num_added_virt_ocs
        // );

        Ok(Some(pair))
    }

    /// Obtain a new random trace with the expected outcome.
    ///
    /// The execution will obey the currently known ordering
    /// constraints.
    ///
    /// All records from clock 0 to `replay_goal` (inclusive) in
    /// `input` will be replayed exactly.
    pub fn get_trace(
        &self,
        expected_outcome: Outcome,
        replay_goal: Clock,
        input: &Path,
        output: &Path,
        unlimited: bool,
        try_hard: bool,
        filter: impl Fn(&Path) -> bool,
    ) -> Result<(), Error> {
        info!(
            "get_trace: attaching constraints, #constraints={}",
            self.constraints.len()
        );
        let input = self.attach_constraints_to_trace(input, replay_goal, &self.constraints)?;
        info!(
            "get_trace: input={}, output={}, replay_goal={}",
            input.display(),
            output.display(),
            replay_goal
        );
        let _replay = EnvScope::new("LOTTO_REPLAY", &input);
        let _record = EnvScope::new("LOTTO_RECORD", &output);
        let _logger = self.set_logger();
        let max_rounds = self.rounds * 10;
        let valid_rounds = if try_hard {
            self.rounds * 10
        } else {
            self.rounds
        };
        let mut flags = self.flags.clone();
        let mut bar = ProgressBar::new(self.report_progress, "", valid_rounds);
        loop {
            if !unlimited
                && (bar.valid_ticks > valid_rounds
                    || bar.valid_ticks == 0 && bar.invalid_ticks > max_rounds)
            {
                warn!("Cannot find satisfying execution in get_trace");
                return Err(Error::ExecutionNotFound {
                    valid: bar.valid_ticks,
                    invalid: bar.invalid_ticks,
                });
            }

            flags.set_by_opt(&FLAG_REPLAY_GOAL, Value::U64(replay_goal));
            flags.set_by_opt(&flag_seed(), Value::U64(prng::next()));

            // Restore ichpt. Ichpt_initial was lost whenever we
            // unmarshal a config record, but it is nevertheless
            // required because we accumulate them in Inflex and other
            // procedures. It is incorrect to set this in the first
            // config record because the trace prefix is only
            // meaningful given the same config.
            //
            // Safety: we are trying to explore NEW behaviors after a
            // known prefix. The prefix is not affected by this. Also,
            // more ichpt means more explored behaviors, so soundness
            // is guaranteed. OTOH, if we miss some ichpt, we may not
            // find the desired outcome at all.
            unsafe {
                raw::vec_union(
                    raw::ichpt_initial(),
                    raw::ichpt_final(),
                    Some(raw::ichpt_item_compare),
                );
            }

            let mut exec = Exec::new_with_filter(&input, &output, &flags, &self.log_file, &filter);
            if let Some(actual_outcome) = exec.run()? {
                bar.tick_valid();
                if expected_outcome == actual_outcome {
                    return Ok(());
                }
            } else {
                bar.tick_invalid();
                continue;
            }
        }
    }

    /// The event at `clock`, adjusted to an OC endpoint, and the clock
    /// delta of that adjustment.  `forward` is set for targets (IIP):
    /// a function entry/exit, which touches no shared state, is replaced
    /// by the task's next real event; for sources (IP) by its previous
    /// one -- the order on the entry/exit only implies these orders.
    fn event_at_clock(
        &self,
        flags: &Flags,
        trace: &Path,
        clock: Clock,
        forward: bool,
    ) -> Result<(Event, i32), Error> {
        let _logger = self.set_logger();
        let event = trace::get_event_at_clk(flags, trace, clock)?;

        if event.t.is_stacktrace() {
            if let Some(e) = trace::get_effective_event_near(flags, trace, clock, event.t.id, forward) {
                info!("{} at clock {} is a function entry/exit; using {} at clock {}",
                      event.t, clock, e.t, e.clk);
                let delta = e.clk as i64 - clock as i64;
                return Ok((e, delta as i32));
            }
            warn!("{} at clock {} is a function entry/exit with no real event {} it",
                  event.t, clock, if forward { "after" } else { "before" });
            return Ok((event, 0));
        }

        if event.t.is_after() {
            let before_event = trace::get_event_at_clk(flags, trace, clock - 1)?;
            if before_event.t.is_before() {
                return Ok((before_event, -1));
            } else {
                return Ok((event, 0));
            }
        } else {
            return Ok((event, 0));
        }
    }

    /// Attach constraints to trace through order_enforcer's config.
    ///
    /// The constraints are attached at the clock goal, and any events
    /// following goal+1 will respect the constraints.
    pub fn attach_constraints_to_trace(
        &self,
        input: &Path,
        goal: Clock,
        constraints: &ConstraintSet,
    ) -> Result<PathBuf, Error> {
        let input_filename = input.file_name().expect("must be a file").to_str().unwrap();
        let out = self.tempdir.join(format!("{}+oc", input_filename));

        let mut rec = Trace::load_file(input);
        rec.trim_to_goal(goal, true);
        handlers::order_enforcer::cli_set_constraints(constraints.clone());
        let r = Record::new_config(goal);
        rec.append(r).expect("append updated oc to trace");
        rec.save(&out);
        // Embed the current constraints into the trace file.  Do not
        // clear constraints for inflex (which will truncate the
        // trace). This sound because (1) a constraint added before
        // its clk does no harm, and (2) a constraint duplicated after
        // its clock will be deduped.

        Ok(out)
    }

    /// Update `constraints_to_update` using records from clock 0 to
    /// clock `goal` (inclusive).
    #[allow(dead_code)]
    pub fn update_constraints(
        &self,
        input: &Path,
        goal: Clock,
        constraints_to_update: &ConstraintSet,
    ) -> Result<ConstraintSet, Error> {
        trace::expand(&self.flags, input, &self.trace_temp, Some(goal));
        let mut constraints = constraints_to_update.clone();
        let mut rec = Trace::load_file(&self.trace_temp);
        while let Some(r) = {
            rec.advance();
            rec.next_any_mut()
        } {
            if r.clk > goal {
                break;
            }
            r.unmarshal();
            let Some(event) = handlers::event::get_event(TaskId(r.id)) else {
                continue;
            };
            // `cnt` is meta. It counts the number of occurrences of (event-except-cnt).
            for constraint in constraints.iter_mut() {
                if constraint.c.target.equals(&event) {
                    constraint.c.target.cnt = constraint.c.target.cnt.saturating_sub(1);
                    if constraint.c.target.cnt == 0 && constraint.c.source.cnt != 0 {
                        panic!(
                            "Source must have been satisfied, source={}, target={}",
                            constraint.c.source, constraint.c.target
                        );
                    }
                }
                if constraint.c.source.equals(&event) {
                    constraint.c.source.cnt = constraint.c.source.cnt.saturating_sub(1);
                }
            }
        }
        Ok(constraints)
    }

    #[allow(dead_code)]
    pub fn has_constraint(&self, rhs: &Constraint) -> bool {
        for c in self.constraints.iter() {
            if c.c.equals(&rhs.c) {
                return true;
            }
        }
        false
    }

    pub fn push_real_constraint(&mut self, c: PrimitiveConstraint) {
        let id = self.get_id();
        let constraint = Constraint {
            c,
            virt: false,
            positive: false,
            id,
        };
        self.constraints.push(constraint.clone());
        handlers::order_enforcer::cli_cfg_constraints().push(constraint);
    }

    fn push_virtual_constraint(&mut self, c: PrimitiveConstraint, positive: bool) {
        let id = self.get_id();
        let constraint = Constraint {
            c,
            virt: true,
            positive,
            id,
        };
        self.constraints.push(constraint.clone());
        handlers::order_enforcer::cli_cfg_constraints().push(constraint);
    }

    fn pop_constraint(&mut self) -> Option<Constraint> {
        handlers::order_enforcer::cli_cfg_constraints().pop();
        self.constraints.pop()
    }

    fn get_id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
}

/// For debugging.
#[allow(dead_code)]
pub fn pause(prompt: &str) -> String {
    use std::io::Write;
    print!("{}", prompt);
    std::io::stdout().flush().unwrap();
    let mut s = String::new();
    std::io::stdin().read_line(&mut s).unwrap();
    s
}
