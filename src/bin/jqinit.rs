//! jqinit - initialize the Job Store schema and default classes.
use clap::Parser;
use jobque_core::db::Db;
use jobque_core::util::home_expand;

#[derive(Parser, Debug)]
#[command(version = jobque_core::model::VERSION)]
struct Args {
    #[arg(long, default_value = jobque_core::model::DEFAULT_DB)]
    db: String,
    #[arg(long = "busy-timeout", default_value_t = 5000)]
    busy_timeout: i64,
}

fn main() {
    let args = Args::parse();
    let db = match Db::open(&args.db, args.busy_timeout) {
        Ok(d) => d,
        Err(e) => { eprintln!("jqinit: {}", e); std::process::exit(1); }
    };
    if let Err(e) = db.init_schema() {
        eprintln!("jqinit: {}", e);
        std::process::exit(1);
    }
    println!("initialized {} (queues: {})", home_expand(&args.db), db.count("queues"));
}
