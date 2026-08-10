use anyhow::Result;
use crate::ipc_client::IpcClient;
use crate::display;
use luci_common::{Config, IpcCommand};
use std::io::{Read, Seek, SeekFrom};

pub async fn execute(client: &IpcClient, filter: Option<&str>, follow: bool) -> Result<()> {
    display::print_header("DAEMON LOGS");

    let config = Config::load().unwrap_or_default();
    let log_path = config.data_dir().join("lucid.log");

    // Best-effort status line (does not block showing logs).
    if let Ok(resp) = client.send(IpcCommand::GetDaemonStatus) {
        if let Some(payload) = resp.payload() {
            let log_level = payload["log_level"].as_str().unwrap_or(&config.log_level);
            display::print_kv("Log file", &log_path.display().to_string());
            display::print_kv("Log level", log_level);
        }
    } else {
        display::print_kv("Log file", &log_path.display().to_string());
    }
    if let Some(f) = filter {
        display::print_kv("Filter", f);
    }
    println!();

    if !log_path.exists() {
        display::print_info("No log file yet. Start the daemon first.");
        println!();
        return Ok(());
    }

    let text = std::fs::read_to_string(&log_path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(200);
    for line in &lines[start..] {
        if filter.map_or(true, |f| line.to_lowercase().contains(&f.to_lowercase())) {
            println!("  {}", line);
        }
    }

    if follow {
        println!();
        println!("  {}Following logs... (Press Ctrl+C to stop){}", display::DIM, display::RESET);
        let mut pos = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    println!();
                    display::print_info("Stopped following logs.");
                    break;
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
                    if let Ok(mut f) = std::fs::File::open(&log_path) {
                        let len = f.metadata().map(|m| m.len()).unwrap_or(pos);
                        if len < pos { pos = 0; } // log rotated/truncated
                        if len > pos {
                            let _ = f.seek(SeekFrom::Start(pos));
                            let mut buf = String::new();
                            if f.read_to_string(&mut buf).is_ok() {
                                for line in buf.lines() {
                                    if filter.map_or(true, |q| line.to_lowercase().contains(&q.to_lowercase())) {
                                        println!("  {}", line);
                                    }
                                }
                            }
                            pos = len;
                        }
                    }
                }
            }
        }
    }

    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_log_level_matching() {
        let filter = "warn";
        let levels = vec!["info", "warn", "error", "debug"];
        let matching: Vec<&str> = levels.iter().copied().filter(|l| l.contains(filter)).collect();
        assert_eq!(matching, vec!["warn"]);
    }

    #[test]
    fn test_log_filter_case() {
        let filter = "Error";
        let levels = vec!["info", "warn", "error", "debug"];
        let matching: Vec<&str> = levels.iter().copied().filter(|l| l.to_lowercase().contains(&filter.to_lowercase())).collect();
        assert_eq!(matching, vec!["error"]);
    }
}
