use lotto::base::{Flags, StableAddressMethod, Value};
use lotto::cli::flags::*;
use lotto::cli::Args;
use lotto::cli::SubCmdResult;
use lotto::engine::flags::*;
use lotto::log::*;
use lotto::*;

use rec_inflex::RecInflex;
use rinflex::error::Error;
use rinflex::handlers::flags::*;
use rinflex::stats::STATS;
use rinflex::*;
use rinflex::interrupt;

#[lotto::subcmd(
    name="rinflex",
    args="",
    desc="Find a minimal set of ordering constraints for a bug to manifest",
    engine_flags=true,
    cli_flags=[
        FLAG_INPUT.get(),
        FLAG_OUTPUT.get(),
        FLAG_VERBOSE.get(),
        FLAG_ROUNDS.get(),
        FLAG_TEMPORARY_DIRECTORY.get(),
        FLAG_NO_PRELOAD.get(),
    ],
    group=raw::subcmd_group::SUBCMD_GROUP_TRACE,
    defaults=|flags: &mut Flags| {
        flags.set_default(&flag_strategy(), Value::Sval(c"pos"));
        flags.set_default(&flag_stable_address_method(),
                          Value::U64(StableAddressMethod::STABLE_ADDRESS_METHOD_MAP as u64));
        flags.set_default(&FLAG_HANDLER_ADDRESS_ENABLED, Value::Bool(true));
        flags.set_default(&FLAG_HANDLER_CAS_ENABLED, Value::Bool(true));
        flags.set_default(&FLAG_HANDLER_EVENT_ENABLED, Value::Bool(true));
        flags.set_default(&FLAG_HANDLER_STACKTRACE_ENABLED, Value::Bool(true));
    }
)]
fn main(args: &mut Args, flags: &mut Flags) -> SubCmdResult {
    main1(args, flags).inspect_err(|e| {
        eprintln!("Error: {}", e);
    })?;
    Ok(())
}

fn main1(_args: &mut Args, flags: &mut Flags) -> Result<(), rinflex::error::Error> {
    envvar_set! {
        "LOTTO_MODIFY_RETURN_CODE" => 1 as u64,
    };
    let verbose = flags.get_uval(&FLAG_VERBOSE);
    cli::logger(verbose);

    info!("rinflex trace: {}", flags.get_sval(&FLAG_INPUT));

    let mut rinflex = RecInflex::new_with_flags(&flags);

    cli::preload(
        flags.get_sval(&FLAG_TEMPORARY_DIRECTORY),
        verbose,
        !flags.is_on(&FLAG_NO_PRELOAD),
        flags.get_sval(&flag_memmgr_runtime()),
        flags.get_sval(&flag_memmgr_user()),
    );

    // Ctrl-C ends the analysis early and continues with the OCs found
    // so far; see rinflex::interrupt.
    interrupt::install();
    interrupt::arm();
    let mut interrupted = false;

    loop {
        if interrupt::requested() {
            interrupted = true;
            break;
        }
        eprintln!(
            "Currently there are {} constraints",
            rinflex.constraints.len()
        );
        for (i, c) in rinflex.constraints.iter().enumerate() {
            eprintln!(
                "=== Constraint {}{}",
                i + 1,
                if c.virt { " [virtual]" } else { "" }
            );
            eprintln!("{}", c.c.display().unwrap());
        }

        let pair = match rinflex.find_next_pair() {
            Ok(Some(pair)) => pair,
            Ok(None) => {
                break;
            }
            // An execution killed by Ctrl-C may surface as any error.
            Err(_) if interrupt::requested() => {
                interrupted = true;
                break;
            }
            Err(Error::ExecutionNotFound { .. }) => {
                eprintln!("Cannot find an execution that satisfied the given constraints. This is likely due to circular constraints or control dependence.");
                break;
            }
            Err(e) => return Err(e),
        };

        let replay_goal = pair.clk;
        rinflex.push_real_constraint(pair);
        match rinflex.reset_input(replay_goal) {
            Ok(()) => {}
            Err(_) if interrupt::requested() => {
                interrupted = true;
                break;
            }
            Err(e) => return Err(e),
        }
    }

    if interrupted {
        // Pruning checks that every run still fails without an OC. An
        // incomplete set does not force the failure, so pruning would
        // only spend time and remove nothing.
        eprintln!("\nAnalysis interrupted; skipping pruning. The OCs below may be incomplete.");
    } else {
        eprintln!("Pruning useless ordering constraints");
        rinflex.prune()?;
        eprintln!(
            "\nThe current constraint set is sufficient to reproduce the bug, stopping"
        );
    }
    let mut num_ocs = 0;
    let mut num_virt_ocs = 0;
    eprintln!("");
    for c in &rinflex.constraints {
        eprintln!(
            "------ . ------ . ------ . ------ . ------ {}",
            if c.virt { "[virtual]" } else { "" }
        );
        eprintln!("{}", c.c.display().unwrap());
        num_ocs += 1;
        if c.virt {
            num_virt_ocs += 1;
        }
    }

    eprintln!("");
    eprintln!(
        "Validating the final constraint set ({} {}runs)",
        rinflex.rounds,
        if interrupted { "failing " } else { "" }
    );
    let report = rinflex.validate(interrupted)?;
    eprintln!("");
    report.print(&rinflex.constraints, verbose > 0);

    eprintln!("");
    eprintln!("#total OCs = {}", num_ocs);
    eprintln!("#virtual OCs = {}", num_virt_ocs);
    STATS.report();

    Ok(())
}
