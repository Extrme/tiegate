//! The load generator: `cargo test --release -p gatewayd --test load` runs
//! the gateway at twice the load target and prints what came through. Options
//! follow `--`; `--help` lists them.

mod common;

use std::path::Path;
use std::process::ExitCode;

use clap::Parser;
use common::{Load, run};

#[derive(Parser)]
#[command(about = "Load run against gatewayd, with the simulator as partner")]
struct Options {
    #[arg(long, default_value_t = 5_000)]
    points: usize,
    /// Changes in a second; the load target is 500.
    #[arg(long, default_value_t = 1_000)]
    rate: u64,
    #[arg(long, default_value_t = 60)]
    seconds: u64,
    /// Without the MQTT output, which needs Docker for its broker.
    #[arg(long)]
    no_mqtt: bool,
    /// How long the partner collects changes before it reports them.
    #[arg(long, default_value_t = 1)]
    buffer_time_s: u64,
}

fn main() -> ExitCode {
    let options = Options::parse();
    let load = Load {
        points: options.points,
        rate: options.rate,
        seconds: options.seconds,
        mqtt: !options.no_mqtt,
        buffer_time_s: options.buffer_time_s,
    };
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("load");
    println!(
        "{} points, {} changes/s for {} s, buffer time {} s; gateway log in {}",
        load.points,
        load.rate,
        load.seconds,
        load.buffer_time_s,
        folder.display()
    );
    let runtime = tokio::runtime::Runtime::new().expect("a runtime");
    let report = runtime.block_on(run(&load, &folder));
    report.print();
    let failures = report.failures();
    for failure in &failures {
        println!("failed: {failure}");
    }
    match failures.is_empty() {
        true => ExitCode::SUCCESS,
        false => ExitCode::FAILURE,
    }
}
