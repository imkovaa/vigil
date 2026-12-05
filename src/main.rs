use std::net::TcpListener;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use vigil::app::{App, Config};
use vigil::{alerts, http, util};

const USAGE: &str = "\
vigil — self-contained observability

USAGE:
    vigil [OPTIONS]

OPTIONS:
    --listen ADDR          address of the web UI and API      [127.0.0.1:9900]
    --data DIR             persist metrics and logs in DIR    [memory only]
    --retention DUR        how long to keep data              [24h]
    --scrape [JOB=]URL     scrape a Prometheus endpoint (repeatable)
    --scrape-interval DUR  scrape and self-monitoring period  [5s]
    --rules FILE           alert rules (replaces the built-in ones)
    --webhook URL          POST firing and resolved alerts as JSON
    --log-capacity N       log lines kept in memory           [200000]
    --demo                 simulate three services with incidents
    --check-rules FILE     validate a rules file and exit
";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vigil: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut config = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            "--listen" => config.listen = value()?,
            "--data" => config.data = Some(PathBuf::from(value()?)),
            "--retention" => config.retention_ms = util::parse_duration(&value()?)?,
            "--scrape" => config.targets.push(value()?),
            "--scrape-interval" => {
                config.scrape_interval_ms = util::parse_duration(&value()?)?.max(1000)
            }
            "--webhook" => config.webhook = Some(value()?),
            "--log-capacity" => {
                config.log_capacity = value()?
                    .parse()
                    .map_err(|_| "--log-capacity expects a number")?
            }
            "--demo" => config.demo = true,
            "--rules" => {
                let file = value()?;
                let text = std::fs::read_to_string(&file).map_err(|e| format!("{file}: {e}"))?;
                config.rules = alerts::parse_rules(&text).map_err(|e| format!("{file}: {e}"))?;
            }
            "--check-rules" => {
                let file = value()?;
                let text = std::fs::read_to_string(&file).map_err(|e| format!("{file}: {e}"))?;
                let rules = alerts::parse_rules(&text).map_err(|e| format!("{file}: {e}"))?;
                println!(
                    "{file}: {} valid rule{}",
                    rules.len(),
                    if rules.len() == 1 { "" } else { "s" }
                );
                return Ok(());
            }
            other => return Err(format!("unknown option {other}\n\n{USAGE}")),
        }
    }

    let listener = TcpListener::bind(&config.listen)
        .map_err(|e| format!("cannot listen on {}: {e}", config.listen))?;
    config.listen = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or(config.listen);
    let app = App::new(config).map_err(|e| e.to_string())?;
    let stats = app.db.read().unwrap().stats();
    println!("vigil listening on http://{}", app.config.listen);
    if let Some(dir) = &app.config.data {
        println!(
            "  data in {} ({} series, {} samples loaded)",
            dir.display(),
            stats.series,
            stats.samples
        );
    }
    if app.config.demo {
        println!("  demo mode: three simulated services (one hour of history on first start)");
    }
    app.start_background();
    let handler_app = app.clone();
    let handler: http::Handler = Arc::new(move |req| handler_app.handle(req));
    http::serve(listener, handler, 8);
    Ok(())
}
