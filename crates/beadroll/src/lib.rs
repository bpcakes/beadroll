mod cli;
mod commands;
mod sys;
#[cfg(test)]
mod testing;

use std::ffi::OsString;
use std::process::ExitCode;

pub fn run() -> ExitCode {
    prepare();
    cli::main()
}

pub fn run_with(argv: Vec<OsString>) -> ExitCode {
    prepare();
    cli::main_with(argv)
}

fn prepare() {
    sys::ignore_file_size_signal();
    sys::keep_inherited_descriptors_from_children();
}
