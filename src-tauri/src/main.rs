// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

fn main() -> ExitCode {
    if let Some(status) = longan_lib::run_cli() {
        return status;
    }
    longan_lib::run();
    ExitCode::SUCCESS
}
