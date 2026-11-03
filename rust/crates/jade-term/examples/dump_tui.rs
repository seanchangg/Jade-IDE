//! Dev probe: run a program in a PTY, type one prompt, and dump the grid
//! with per-cell attributes so a detector can learn the program's styling.
use jade_term::{Cell, Color, TermManager};
use std::path::Path;
use std::time::Duration;

fn attr(c: &Cell) -> String {
    let col = |x: Color| match x {
        Color::Default => "d".to_string(),
        Color::Named(i) => format!("n{i}"),
        Color::Indexed(i) => format!("i{i}"),
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
    };
    format!(
        "{}/{}{}{}{}{}",
        col(c.fg),
        col(c.bg),
        if c.flags.bold { "B" } else { "" },
        if c.flags.italic { "I" } else { "" },
        if c.flags.underline { "U" } else { "" },
        if c.flags.inverse { "V" } else { "" }
    )
}

#[tokio::main]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    let cwd = &a[1];
    let cmd = &a[2];
    let prompt = &a[3];
    let wait: u64 = a.get(4).and_then(|s| s.parse().ok()).unwrap_or(40);
    let m = TermManager::new();
    let id = m.create(Path::new(cwd)).unwrap();
    m.resize(id, 100, 45);
    tokio::time::sleep(Duration::from_millis(800)).await;
    m.write(id, format!("{cmd}\r").as_bytes());
    tokio::time::sleep(Duration::from_secs(8)).await;
    m.write(id, prompt.as_bytes());
    tokio::time::sleep(Duration::from_millis(600)).await;
    m.write(id, b"\r");
    tokio::time::sleep(Duration::from_secs(wait)).await;
    let snap = m.snapshot(id).unwrap();
    for (i, row) in snap.scrollback.iter().chain(snap.cells.iter()).enumerate() {
        let text: String = row.iter().map(|c| c.ch).collect();
        let text = text.trim_end();
        if text.is_empty() {
            println!("{i:3}|");
            continue;
        }
        println!("{i:3}|{text}");
        let mut last = String::new();
        let mut attrs = Vec::new();
        for (ci, c) in row.iter().enumerate() {
            let s = attr(c);
            if s != last {
                attrs.push(format!("@{ci}:{s}"));
                last = s;
            }
        }
        println!("   |    {}", attrs.join(" "));
    }
    m.write(id, b"/exit\r");
    tokio::time::sleep(Duration::from_secs(2)).await;
    m.destroy(id);
    tokio::time::sleep(Duration::from_millis(500)).await;
}
