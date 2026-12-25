#![forbid(unsafe_code)]

use std::env;

fn main() {
    // Only the FH release build is paired with an immutable source tree.
    #[cfg(internal)]
    if env::args_os().len() == 2
        && env::args_os()
            .nth(1)
            .is_some_and(|arg| arg == "--fh-source-id")
    {
        println!(
            "{}",
            option_env!("FH_JLOGTAIL_SOURCE_ID").unwrap_or("unbound")
        );
        return;
    }
    match jlogtail::run_cli(env::args().skip(1).collect()) {
        Ok(()) => (),
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    }
}
