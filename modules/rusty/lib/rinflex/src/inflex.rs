use std::path::{Path, PathBuf};

use lotto::base::{Clock, Flags, Trace};
use lotto::base::{EnvScope, Value};
use lotto::cli::flags::*;
use lotto::cli::prng;
use lotto::engine::flags::*;
use lotto::log::*;
use lotto::owned::Owned;
use lotto::raw;

use crate::error::Error;
use crate::exec::Exec;
use crate::progress::ProgressBar;

mod search;

pub struct Inflex {
    input: PathBuf,
    pub output: PathBuf,

    //
    // input
    // will be determined on construction
    //
    pub flags: Owned<Flags>,
    pub last_clk: Clock,

    //
    // temporary files
    //
    pub temp_output: PathBuf,
    pub candidate: PathBuf,
    /// If set, fast searches save each valid counterexample here.
    /// Left untouched when the search produces no counterexample.
    pub counterexample: Option<PathBuf>,

    //
    // search
    //
    pub rounds: u64,
    pub min: Clock,

    //
    // other parameters
    //
    pub report_progress: bool,

    //
    // debug
    //
    pub log_level: LogLevel,
    pub log_file: PathBuf,
}

impl Inflex {
    /// Create an Inflex request using parameters specified by the
    /// lotto flags.
    ///
    /// This is equivalent to calling [`new_with_flags_and_input`]
    /// with `FLAG_INPUT`.
    pub fn new_with_flags(flags: &Flags) -> Inflex {
        let input = flags.get_path_buf(&FLAG_INPUT);
        Self::new_with_flags_and_input(flags, &input)
    }

    /// Create an Inflex request using parameters specified by the
    /// lotto flags and the input trace.
    pub fn new_with_flags_and_input(flags: &Flags, input: &Path) -> Inflex {
        let mut rec = Trace::load_file(input.to_str().unwrap());
        let last = rec.last().expect("Last record in the input trace");
        let last_clk = last.clk;

        let output = flags.get_path_buf(&FLAG_OUTPUT);

        let tempdir = flags.get_path_buf(&FLAG_TEMPORARY_DIRECTORY);
        let candidate = tempdir.join("inflex.candidate.trace");
        let temp_output = tempdir.join("inflex.temp.trace");
        let log_file = tempdir.join("inflex.log");

        let rounds = flags.get_uval(&FLAG_ROUNDS);

        Inflex {
            input: input.to_owned(),
            output,
            flags: flags.to_owned(),
            last_clk,
            candidate,
            temp_output,
            counterexample: None,
            report_progress: true,
            rounds,
            min: 0,
            log_level: LogLevel::from_verbose_count(flags.get_uval(&FLAG_VERBOSE)),
            log_file,
        }
    }

    /// Reset the input trace and other input-related arguments.
    pub fn set_input(&mut self, input: &Path) {
        let mut rec = Trace::load_file(input.to_str().unwrap());
        rec.next(raw::record::RECORD_CONFIG)
            .expect("config record in the input trace")
            .unmarshal();
        let last = rec.last().expect("Last record in the input trace");
        let last_clk = last.clk;
        self.input = input.to_owned();
        self.last_clk = last_clk;
    }

    pub fn input(&self) -> &Path {
        &self.input
    }

    pub fn set_logger(&self) -> [EnvScope; 2] {
        let log_level = EnvScope::new("LOTTO_LOGGER_LEVEL", self.log_level.for_sut_log().to_str());
        let log_file = EnvScope::new("LOTTO_LOGGER_FILE", &self.log_file);
        [log_level, log_file]
    }

    /// Find the inverse inflection point.
    pub fn run_inverse(&self) -> Result<Clock, Error> {
        let mut flags = self.flags.clone();

        let _env_replay = EnvScope::new("LOTTO_REPLAY", &self.input);
        let _env_record = EnvScope::new("LOTTO_RECORD", &self.temp_output);
        let _logger = self.set_logger();

        // If it's unlikely to hit the bug, the probablistical
        // algorithm will just return 0. Use a slower but perhaps
        // stabler algorithm here.
        binary_search(self.min, self.last_clk, |clk| {
            let mut bar = ProgressBar::new(self.report_progress, "", self.rounds);
            bar.set_prefix_string(format!("IIP={}", clk));
            flags.set_by_opt(&FLAG_REPLAY_GOAL, Value::U64(clk));
            let success_forever = always(self.rounds, || loop {
                flags.set_by_opt(&flag_seed(), Value::U64(prng::next()));
                let mut exec = Exec::new(&self.input, &self.temp_output, &flags, &self.log_file);
                if let Some(outcome) = exec.run()? {
                    bar.tick_valid();
                    return Ok(outcome.is_success());
                } else {
                    bar.tick_invalid();
                }
            })?;
            Ok(success_forever)
        })
    }

    pub fn run_inverse_fast(&self) -> Result<Clock, Error> {
        let mut flags = self.flags.clone();

        let mut iip = self.min;
        let mut last_iip = 0;
        let mut confidence = 0;
        let mut samples = search::Samples::default();
        let mut witness_clk: Option<Clock> = None;

        if self.report_progress {
            info!("inverse inflex input = {}", self.input.display());
        }

        let _env_replay = EnvScope::new("LOTTO_REPLAY", &self.input);
        let _env_record = EnvScope::new("LOTTO_RECORD", &self.temp_output);
        let _logger = self.set_logger();

        let mut bar = ProgressBar::new(self.report_progress, "", self.rounds);
        while confidence <= self.rounds && iip < self.last_clk {
            iip = search::binary_search(iip, self.last_clk, |clk| {
                samples.probe(clk, self.rounds, || {
                    flags.set_by_opt(&FLAG_REPLAY_GOAL, Value::U64(clk));
                    flags.set_by_opt(&flag_seed(), Value::U64(prng::next()));
                    let mut exec =
                        Exec::new(&self.input, &self.temp_output, &flags, &self.log_file);
                    match exec.run()? {
                        Some(outcome) => {
                            // Keep the witness with the highest replay goal: a
                            // later probe at a lower clock follows the input for
                            // a shorter prefix, so callers that continue from the
                            // counterexample past the found point would run off
                            // its end.
                            if outcome.is_fail() && witness_clk.map_or(true, |w| clk >= w) {
                                if let Some(path) = &self.counterexample {
                                    std::fs::copy(&self.temp_output, path)?;
                                    witness_clk = Some(clk);
                                }
                            }
                            Ok::<_, Error>(Some(outcome.is_success()))
                        }
                        None => {
                            bar.tick_invalid();
                            Ok(None)
                        }
                    }
                })
            })?;

            if iip == last_iip {
                confidence += 1;
                bar.tick_valid();
            } else {
                last_iip = iip;
                confidence = 1;
                let mut rec = Trace::load_file(&self.input);
                rec.truncate(&self.candidate, iip);

                // Start a new progress bar.  The idea is to keep a
                // trace of attempted clocks on the terminal.
                bar = ProgressBar::new(self.report_progress, "", self.rounds);
                bar.set_prefix_string(format!("IIP={}", iip));
            }
        }

        Ok(iip)
    }

    /// Find the (normal) inflection point using probablistic binary
    /// search.
    pub fn run(&self) -> Result<Clock, Error> {
        let mut flags = self.flags.clone();

        let _env_replay = EnvScope::new("LOTTO_REPLAY", &self.input);
        let _env_record = EnvScope::new("LOTTO_RECORD", &self.temp_output);
        let _logger = self.set_logger();

        binary_search(self.min, self.last_clk, |clk| {
            let mut bar = ProgressBar::new(self.report_progress, "", self.rounds);
            bar.set_prefix_string(format!("IP={}", clk));
            flags.set_by_opt(&FLAG_REPLAY_GOAL, Value::U64(clk));
            let fail_forever = always(self.rounds, || loop {
                flags.set_by_opt(&flag_seed(), Value::U64(prng::next()));
                let mut exec = Exec::new(&self.input, &self.temp_output, &flags, &self.log_file);
                if let Some(outcome) = exec.run()? {
                    bar.tick_valid();
                    return Ok(outcome.is_fail());
                } else {
                    bar.tick_invalid();
                }
            })?;
            Ok(fail_forever)
        })
    }

    /// The fast probablistic binary search.
    pub fn run_fast(&self) -> Result<Clock, Error> {
        let mut flags = self.flags.clone();

        let mut ip = self.min;
        let mut last_ip = 0;
        let mut confidence = 0;
        let mut samples = search::Samples::default();
        let mut witness_clk: Option<Clock> = None;

        if self.report_progress {
            info!("inflex input = {}", self.input.display());
        }

        let _env_replay = EnvScope::new("LOTTO_REPLAY", &self.input);
        let _env_record = EnvScope::new("LOTTO_RECORD", &self.temp_output);
        let _logger = self.set_logger();

        let mut bar = ProgressBar::new(self.report_progress, "", self.rounds);
        while confidence <= self.rounds && ip < self.last_clk {
            ip = search::binary_search(ip, self.last_clk, |clk| {
                samples.probe(clk, self.rounds, || {
                    flags.set_by_opt(&FLAG_REPLAY_GOAL, Value::U64(clk));
                    flags.set_by_opt(&flag_seed(), Value::U64(prng::next()));
                    let mut exec =
                        Exec::new(&self.input, &self.temp_output, &flags, &self.log_file);
                    match exec.run()? {
                        Some(outcome) => {
                            // Keep the witness with the highest replay goal: a
                            // later probe at a lower clock follows the input for
                            // a shorter prefix, so callers that continue from the
                            // counterexample past the found point would run off
                            // its end.
                            if outcome.is_success() && witness_clk.map_or(true, |w| clk >= w) {
                                if let Some(path) = &self.counterexample {
                                    std::fs::copy(&self.temp_output, path)?;
                                    witness_clk = Some(clk);
                                }
                            }
                            Ok::<_, Error>(Some(outcome.is_fail()))
                        }
                        None => {
                            bar.tick_invalid();
                            Ok(None)
                        }
                    }
                })
            })?;

            if ip == last_ip {
                confidence += 1;
                bar.tick_valid();
            } else {
                last_ip = ip;
                confidence = 1;
                let mut rec = Trace::load_file(&self.input);
                rec.truncate(&self.candidate, ip);

                // Start a new progress bar.  The idea is to keep a
                // trace of attempted clocks on the terminal.
                bar = ProgressBar::new(self.report_progress, "", self.rounds);
                bar.set_prefix_string(format!("IP={}", ip));
            }
        }

        Ok(ip)
    }
}

/// Generic binary search.
///
/// - If `pred` returns `true`, cut the right half.
/// - If `pred` returns `false`, cut the left half.
pub fn binary_search(
    mut l: u64,
    mut r: u64,
    mut pred: impl FnMut(u64) -> Result<bool, Error>,
) -> Result<u64, Error> {
    while r > l {
        let x = l + (r - l) / 2;
        if pred(x)? {
            r = x;
        } else {
            l = x + 1;
        }
    }
    Ok(r)
}

/// Check if `pred` is always true, probablistically.
pub fn always(rounds: u64, mut pred: impl FnMut() -> Result<bool, Error>) -> Result<bool, Error> {
    for _ in 0..rounds {
        if !pred()? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[derive(Clone, Copy)]
pub enum LogLevel {
    Silent,
    Debug,
    Info,
    Error,
}

impl LogLevel {
    /// Level for the SUT's private log file.  That file is only read to
    /// classify runtime errors (e.g. "Replay mismatch!") and is removed
    /// afterwards, so it is never silenced: at "silent" the runtime does not
    /// open it at all and every runtime error loses its explanation.
    pub fn for_sut_log(self) -> LogLevel {
        match self {
            LogLevel::Silent => LogLevel::Error,
            other => other,
        }
    }

    pub fn to_str(&self) -> &'static str {
        use LogLevel::*;
        match self {
            Silent => "silent",
            Debug => "debug",
            Info => "info",
            Error => "error",
        }
    }

    pub fn from_verbose_count(verbose: u64) -> LogLevel {
        let patterns = [
            (1, LogLevel::Error),
            (2, LogLevel::Error),
            (3, LogLevel::Info),
            (4, LogLevel::Info),
            (5, LogLevel::Debug),
            (6, LogLevel::Debug),
        ];
        for (count, level) in patterns.into_iter() {
            if verbose == count {
                return level;
            }
        }
        if verbose > 6 {
            return LogLevel::Debug;
        }
        LogLevel::Silent
    }
}

impl ToString for LogLevel {
    fn to_string(&self) -> String {
        self.to_str().to_string()
    }
}
