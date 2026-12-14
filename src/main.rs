//! kv.rs — CLI (clap) y REPL interactivo.
//!
//! Modos de uso:
//! * Modo comando: `kv-rs set <k> <v>` / `get` / `del` / `compact` / `stats` / `scan`.
//! * Modo interactivo: `kv-rs shell` (o `kv-rs` a secas).
//!
//! Los formatos de salida son contrato del binding Python.

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use kv_rs_core::KvStore;

#[derive(Parser)]
#[command(
    name = "kv-rs",
    version,
    about = "kv.rs: almacén clave-valor embebido con WAL persistente"
)]
struct Cli {
    /// Directorio de datos (dentro vive kv-rs.wal)
    #[arg(
        short,
        long,
        global = true,
        default_value = "kv-rs-data",
        env = "KV_RS_PATH"
    )]
    path: PathBuf,

    /// Desactiva el fsync por escritura (rápido, pero menos durabilidad)
    #[arg(long, global = true)]
    no_sync: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Crea o sobrescribe clave con valor
    Set {
        /// Clave
        key: String,
        /// Valor (usa comillas para espacios)
        value: String,
    },
    /// Lee el valor de una clave
    Get {
        /// Clave
        key: String,
    },
    /// Elimina una clave
    #[command(alias = "delete")]
    Del {
        /// Clave
        key: String,
    },
    /// Compacta el WAL purgando sobrescritos y borrados
    Compact,
    /// Estadísticas del motor (formato clave=valor)
    Stats,
    /// Lista todas las claves vivas
    Scan,
    /// REPL interactivo (modo por defecto sin subcomando)
    Shell,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let store = match KvStore::open(&cli.path) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    store.set_sync_writes(!cli.no_sync);

    let code = match cli.command.unwrap_or(Command::Shell) {
        Command::Set { key, value } => match store.set(key.as_bytes(), value.as_bytes()) {
            Ok(()) => {
                println!("OK");
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                2
            }
        },
        Command::Get { key } => match store.get(key.as_bytes()) {
            Ok(Some(value)) => {
                println!("{}", String::from_utf8_lossy(&value));
                0
            }
            Ok(None) => {
                println!("nil");
                1
            }
            Err(e) => {
                eprintln!("error: {e}");
                2
            }
        },
        Command::Del { key } => match store.delete(key.as_bytes()) {
            Ok(true) => {
                println!("OK");
                0
            }
            Ok(false) => {
                println!("nil");
                1
            }
            Err(e) => {
                eprintln!("error: {e}");
                2
            }
        },
        Command::Compact => match store.compact() {
            Ok(report) => {
                println!("compact=true");
                println!("keys={}", report.keys);
                println!("bytes_before={}", report.bytes_before);
                println!("bytes_after={}", report.bytes_after);
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                2
            }
        },
        Command::Stats => match store.stats_text() {
            Ok(text) => {
                print!("{text}");
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                2
            }
        },
        Command::Scan => match store.iter() {
            Ok(pairs) => {
                if pairs.is_empty() {
                    println!("(vacío)");
                }
                for (k, v) in pairs {
                    println!(
                        "{} = {}",
                        String::from_utf8_lossy(&k),
                        String::from_utf8_lossy(&v)
                    );
                }
                0
            }
            Err(e) => {
                eprintln!("error: {e}");
                2
            }
        },
        Command::Shell => shell(&store),
    };
    ExitCode::from(code as u8)
}

/// REPL interactivo sobre un store ya abierto.
fn shell(store: &KvStore) -> i32 {
    println!("kv.rs v{} — REPL interactivo", env!("CARGO_PKG_VERSION"));
    println!("Datos: {}", store.wal_path().display());
    println!("Comandos: SET <k> <v> | GET <k> | DEL <k> | COMPACT | STATS | SCAN | HELP | EXIT");
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    loop {
        print!("kv.rs> ");
        if io::stdout().flush().is_err() {
            return 0;
        }
        let line = match lines.next() {
            Some(Ok(line)) => line,
            Some(Err(_)) | None => {
                println!();
                return 0;
            }
        };
        let args = split_args(&line);
        if args.is_empty() {
            continue;
        }
        match args[0].to_ascii_lowercase().as_str() {
            "set" if args.len() >= 3 => {
                            let value = args[2..].join(" ");
                match store.set(args[1].as_bytes(), value.as_bytes()) {
                    Ok(()) => println!("OK"),
                    Err(e) => println!("error: {e}"),
                }
            }
            "set" => println!("uso: SET <clave> <valor>"),
            "get" if args.len() == 2 => match store.get(args[1].as_bytes()) {
                Ok(Some(value)) => println!("{}", String::from_utf8_lossy(&value)),
                Ok(None) => println!("nil"),
                Err(e) => println!("error: {e}"),
            },
            "get" => println!("uso: GET <clave>"),
            "del" | "delete" if args.len() == 2 => match store.delete(args[1].as_bytes()) {
                Ok(true) => println!("OK"),
                Ok(false) => println!("nil"),
                Err(e) => println!("error: {e}"),
            },
            "del" | "delete" => println!("uso: DEL <clave>"),
            "compact" => match store.compact() {
                Ok(report) => println!(
                    "compactado: {} claves vivas, {} → {} bytes",
                    report.keys, report.bytes_before, report.bytes_after
                ),
                Err(e) => println!("error: {e}"),
            },
            "stats" => match store.stats_text() {
                Ok(text) => print!("{text}"),
                Err(e) => println!("error: {e}"),
            },
            "scan" => match store.iter() {
                Ok(pairs) if pairs.is_empty() => println!("(vacío)"),
                Ok(pairs) => {
                    for (k, v) in pairs {
                        println!(
                            "{} = {}",
                            String::from_utf8_lossy(&k),
                            String::from_utf8_lossy(&v)
                        );
                    }
                }
                Err(e) => println!("error: {e}"),
            },
            "help" | "?" => {
                println!("SET <k> <v> | GET <k> | DEL <k> | COMPACT | STATS | SCAN | EXIT")
            }
            "exit" | "quit" | "salir" => return 0,
            other => println!("comando desconocido: {other} (HELP para ayuda)"),
        }
    }
}

/// Divide una línea en argumentos respetando comillas dobles.
fn split_args(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut started = false;
    for c in line.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                started = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if started || !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started || !current.is_empty() {
        out.push(current);
    }
    out
}
