use std::io::{self, BufRead, Write};
use std::path::PathBuf;

fn main() -> io::Result<()> {
    let name = std::env::args().last().unwrap();
    if name == "--version" {
        println!("2.1.318 (Claude Code)");
        return Ok(());
    }
    assert!(matches!(name.as_str(), "first" | "second"));
    let root = PathBuf::from(std::env::var_os("CORVID_FIXTURE_DIR").unwrap());
    emit_status(if name == "first" { "working" } else { "idle" })?;
    std::fs::write(root.join(format!("ready-{name}")), "")?;
    for line in io::stdin().lock().lines() {
        let line = line?;
        std::fs::write(root.join(format!("input-{name}")), &line)?;
        if line == format!("deck-focus-{name}") {
            let state = if name == "first" {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                while !root.join("finish-turn").exists() {
                    assert!(std::time::Instant::now() < deadline, "waiting for tooltip");
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                "done"
            } else {
                "working"
            };
            emit_status(state)?;
        }
    }
    Ok(())
}

fn emit_status(state: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    write!(stdout, "\x1b]7501;state={state}:app=claude\x07")?;
    stdout.flush()
}
