//! Language Server binary entry point for m68k-lsp.

use clap::Parser;
use std::path::PathBuf;
use tower_lsp::{LspService, Server};

use m68k_core::cpu_gate::validate_cpu_name;
use m68k_lsp::Backend;
use m68k_lsp::diagnostics::LinterConfig;

#[derive(Parser, Debug)]
#[command(
    name = "m68k-lsp",
    about = "Language Server Protocol daemon for Motorola 68000 assembly",
    version
)]
struct Cli {
    /// Target CPU model (68000, 68010, 68020, 68030, 68040, 68060)
    #[arg(short, long, default_value = "68000")]
    cpu: String,

    /// Accept 68881/68882 instructions on a 68000 or 68010 as well, as a
    /// build with `m68k-asm --fpu` does
    #[arg(long)]
    fpu: bool,

    /// Add a directory to the INCLUDE search path (repeatable)
    #[arg(short = 'I', long = "include", value_name = "DIR")]
    include_paths: Vec<PathBuf>,

    /// Program to assemble for diagnostics: a file it includes is checked
    /// as part of it instead of on its own
    #[arg(long, value_name = "FILE")]
    main: Option<PathBuf>,

    /// Report a routine returning or jumping on with the stack pointer off
    /// its entry level, or a line reached with different stack heights
    #[arg(long)]
    stack_check: bool,

    /// Warn about TST/CMP/BTST whose condition codes every following path
    /// overwrites before any instruction reads them
    #[arg(long)]
    flag_check: bool,

    /// Check with the assembler's size-changing optimizations, as a build
    /// with `m68k-asm --optimize` assembles the program
    #[arg(long)]
    optimize: bool,

    /// Origin address the build assembles at (hex with $ or 0x, or decimal)
    #[arg(long, default_value = "0", value_parser = parse_origin)]
    origin: u32,

    /// Communicate via stdio (default mode for LSP clients)
    #[arg(long, default_value = "true")]
    stdio: bool,
}

fn parse_origin(s: &str) -> Result<u32, String> {
    let value = m68k_core::utils::parse_number(s)?;
    u32::try_from(value).map_err(|_| format!("origin {s} does not fit in 32 bits"))
}

#[tokio::main]
async fn main() {
    let args = Cli::parse();

    if let Err(e) = validate_cpu_name(&args.cpu) {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }

    let min_cpu = match args.cpu.as_str() {
        "68010" => m68k_core::cpu_gate::MinCpu::Mc68010,
        "68020" => m68k_core::cpu_gate::MinCpu::Mc68020,
        "68030" => m68k_core::cpu_gate::MinCpu::Mc68030,
        "68040" => m68k_core::cpu_gate::MinCpu::Mc68040,
        "68060" => m68k_core::cpu_gate::MinCpu::Mc68060,
        _ => m68k_core::cpu_gate::MinCpu::Mc68000,
    };

    let (stdin, relay) = m68k_lsp::frames::filtered(tokio::io::stdin());
    let stdout = tokio::io::stdout();

    let (service, socket) = LspService::build(|client| {
        let backend = Backend::new(client);
        let config = LinterConfig {
            cpu: min_cpu,
            fpu: args.fpu,
            include_paths: args.include_paths.clone(),
            main_file: args.main.clone(),
            stack_check: args.stack_check,
            flag_check: args.flag_check,
            optimize: args.optimize,
            origin: args.origin,
        };
        let config_slot = backend.config.clone();
        let workspace = backend.workspace.clone();
        tokio::spawn(async move {
            let mut ws = workspace.write().await;
            for dir in &config.include_paths {
                ws.add_include_dir(dir.clone());
            }
            *config_slot.write().await = config;
        });
        backend
    })
    .custom_method("m68k/cycleSum", Backend::cycle_sum)
    .finish();

    Server::new(stdin, stdout, socket).serve(service).await;
    // Reading standard input blocks a thread that would keep the process
    // alive. The protocol wants a failure for `exit` without `shutdown`.
    let shutdown = matches!(relay.await, Ok(Ok(true)));
    std::process::exit(i32::from(!shutdown));
}
