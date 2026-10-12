mod app;
mod bridge;
mod claude;
mod config;
mod gitlab;
mod plane;
mod plane_cache;
mod simplicate;
mod tools;
mod ui;

use anyhow::{Context, Result};
use chrono::{Local, NaiveDate};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Spawned by `claude`; must not touch the terminal or need config.
    if args.first().map(String::as_str) == Some("mcp-bridge") {
        let socket = args.get(1).context("usage: simplr mcp-bridge <socket>")?;
        return bridge::run_bridge(socket).await;
    }

    let cfg = config::load()?;
    let model = cfg.model.clone();
    let plane = cfg.plane.clone().map(plane::Plane::new);
    let gitlab = cfg.gitlab.clone().map(gitlab::GitLab::new);
    let api = simplicate::Simplicate::new(cfg);

    match args.first().map(String::as_str) {
        None => app::run(api, plane, gitlab, model).await?,
        Some("ask") => app::ask(api, plane, gitlab, model, args[1..].join(" ")).await?,
        Some("preview") => {
            let n = |i: usize, d: u16| args.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
            app::preview(api, plane, gitlab, model, n(1, 160), n(2, 45)).await?
        }
        Some("whoami") => println!("{} ({})", api.whoami().await?, api.employee_id()),
        Some("day") => {
            let date = match args.get(1) {
                Some(d) => NaiveDate::parse_from_str(d, "%Y-%m-%d").context("date must be YYYY-MM-DD")?,
                None => Local::now().date_naive(),
            };
            let hours = api.hours(date, date).await?;
            for h in &hours {
                let time = if h.is_time_defined {
                    h.start_date.get(11..16).unwrap_or("--:--")
                } else {
                    "     "
                };
                println!(
                    "{time}  {:>5.2}h  {:<28}  {}",
                    h.hours,
                    h.projectservice.name,
                    h.note.as_deref().unwrap_or("").lines().next().unwrap_or(""),
                );
            }
            println!("total {:.2}h", hours.iter().map(|h| h.hours).sum::<f64>());
        }
        Some(other) => anyhow::bail!("unknown command {other:?} (try: no args for the TUI, whoami, day [YYYY-MM-DD])"),
    }
    Ok(())
}
