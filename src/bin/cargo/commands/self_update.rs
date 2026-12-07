use crate::command_prelude::*;

pub fn cli() -> Command {
    subcommand("self-update")
        .about("Update huacnlee/cargo to its latest release")
        .arg_silent_suggestion()
        .after_help(
            "Installs the latest release over the installed cargo, as the daily \
             background check does, but now and whatever CARGO_FORK_AUTO_UPDATE or \
             CI say. Builds running with the old cargo are not disturbed.\n",
        )
}

pub fn exec(gctx: &mut GlobalContext, _args: &ArgMatches) -> CliResult {
    crate::self_update::run_now(gctx)?;
    Ok(())
}
