use std::{
    collections::VecDeque,
    io::{self, BufWriter, IsTerminal, Write},
    thread,
    time::Duration,
};

use crossterm::{
    cursor, queue,
    style::Print,
    terminal::{self, Clear, ClearType},
};
use tokio::{sync::mpsc, time::Instant};

const HASHRATE_WINDOW: Duration = Duration::from_secs(10);
const REFRESH_INTERVAL: Duration = Duration::from_millis(200);
pub(crate) const HISTORY_CAPACITY: usize = 256;

pub(crate) struct HashrateWindow {
    samples: VecDeque<(Instant, u64)>,
}

impl HashrateWindow {
    pub(crate) fn new(now: Instant, completed: u64) -> Self {
        Self { samples: VecDeque::from([(now, completed)]) }
    }

    pub(crate) fn sample(&mut self, now: Instant, completed: u64) -> f64 {
        self.samples.push_back((now, completed));
        let elapsed = now.saturating_duration_since(self.samples[0].0).min(HASHRATE_WINDOW);
        if elapsed.is_zero() {
            self.samples.pop_front();
            return 0.0;
        }
        let cutoff = now - elapsed;
        while self.samples.get(1).is_some_and(|&(at, _)| at <= cutoff) {
            self.samples.pop_front();
        }
        let (first_at, first_count) = self.samples[0];
        let mut hashes = completed.wrapping_sub(first_count) as f64;
        if first_at < cutoff {
            // Estimate the counter at the window boundary from the samples around it.
            let (next_at, next_count) = self.samples[1];
            let fraction = (cutoff - first_at).as_secs_f64() / (next_at - first_at).as_secs_f64();
            hashes -= next_count.wrapping_sub(first_count) as f64 * fraction;
        }
        hashes.max(0.0) / elapsed.as_secs_f64()
    }
}

pub(crate) fn start_display(
    messages: mpsc::Receiver<String>,
    snapshot: impl FnMut(Instant) -> (Vec<String>, Vec<String>) + Send + 'static,
) -> io::Result<()> {
    start_display_with(messages, snapshot, Display::new)
}

pub(crate) fn start_display_with<W: Write>(
    mut messages: mpsc::Receiver<String>,
    mut snapshot: impl FnMut(Instant) -> (Vec<String>, Vec<String>) + Send + 'static,
    create_display: impl FnOnce() -> Display<W> + Send + 'static,
) -> io::Result<()> {
    // A stalled terminal may never return. Keep its thread out of Tokio's shutdown path.
    thread::Builder::new().name("worker-console".into()).spawn(move || {
        let mut display = create_display();
        loop {
            let now = Instant::now();
            let (active, panel) = snapshot(now);
            if display.refresh(now, &active, &panel, &mut messages).is_err()
                || (messages.is_closed() && messages.is_empty())
            {
                return;
            }
            thread::sleep(REFRESH_INTERVAL);
        }
    })?;
    Ok(())
}

pub(crate) struct Display<W> {
    terminal: bool,
    output: W,
    console: Console,
    last_snapshot: Option<Instant>,
}

impl Display<BufWriter<io::Stdout>> {
    fn new() -> Self {
        let stdout = io::stdout();
        let terminal = stdout.is_terminal();
        #[cfg(windows)]
        let terminal = terminal && crossterm::ansi_support::supports_ansi();
        #[cfg(unix)]
        let terminal = terminal && std::env::var_os("TERM").is_none_or(|term| term != "dumb");
        Self {
            terminal,
            output: BufWriter::new(stdout),
            console: Console::default(),
            last_snapshot: None,
        }
    }
}

impl<W: Write> Display<W> {
    #[cfg(test)]
    pub(crate) fn redirected(output: W) -> Self {
        Self { terminal: false, output, console: Console::default(), last_snapshot: None }
    }

    fn refresh(
        &mut self,
        now: Instant,
        active: &[String],
        panel: &[String],
        messages: &mut mpsc::Receiver<String>,
    ) -> io::Result<()> {
        let mut received = Vec::new();
        for _ in 0..HISTORY_CAPACITY {
            let Ok(message) = messages.try_recv() else { break };
            received.push(message);
        }
        if self.terminal {
            if let Ok((width, height)) = terminal::size() {
                if let Some(frame) = terminal_frame(width, height, active, panel) {
                    return self
                        .console
                        .draw(&mut self.output, width, height, frame, &received);
                }
            }
        }
        self.console.frame.clear();
        for line in received {
            writeln!(self.output, "{line}")?;
        }
        if self
            .last_snapshot
            .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(10))
        {
            for line in panel {
                writeln!(self.output, "{}", line.trim_end())?;
            }
            self.last_snapshot = Some(now);
        }
        self.output.flush()
    }
}

#[derive(Default)]
struct Console {
    width: u16,
    top: u16,
    frame: Vec<String>,
}

impl Console {
    fn draw(
        &mut self,
        output: &mut impl Write,
        width: u16,
        height: u16,
        frame: Vec<String>,
        history: &[String],
    ) -> io::Result<()> {
        let bottom = height - 1;
        let top = bottom - frame.len() as u16;
        if self.frame.is_empty() {
            // Give the view room without clearing the shell's previous scrollback.
            write!(output, "{}", "\r\n".repeat(usize::from(height)))?;
            output.flush()?;
        } else if top > self.top {
            queue!(
                output,
                cursor::MoveTo(0, self.top),
                Clear(ClearType::FromCursorDown)
            )?;
        }

        if history.is_empty() {
            for (row, line) in frame.iter().enumerate() {
                if width != self.width || top != self.top || self.frame.get(row) != Some(line) {
                    queue!(
                        output,
                        cursor::MoveTo(0, top + row as u16),
                        Clear(ClearType::CurrentLine),
                        Print(line)
                    )?;
                }
            }
        } else {
            // Write finished jobs before redrawing the live lines. The extra newlines scroll
            // the finished history up in the main buffer and leave the panel at the same rows.
            queue!(
                output,
                cursor::MoveTo(0, top),
                Clear(ClearType::FromCursorDown)
            )?;
            for line in wrap_rows(history, usize::from(width - 1))
                .iter()
                .chain(&frame)
            {
                queue!(output, Print(line), Print("\r\n"))?;
            }
        }
        queue!(output, cursor::MoveTo(0, bottom))?;
        output.flush()?;
        self.width = width;
        self.top = top;
        self.frame = frame;
        Ok(())
    }
}

fn terminal_frame(
    width: u16,
    height: u16,
    active: &[String],
    panel: &[String],
) -> Option<Vec<String>> {
    if width < 35 {
        return None;
    }
    let width = usize::from(width - 1);
    let panel = wrap_rows(panel, width);
    // Reserve the same number of rows per card even when a card is waiting for work.
    let max_active = "GPU 255 | Блок #4294967295 | Nonce: 18.45E | Найдено шар: 4294967296 | Принято: 4294967296".to_owned();
    let rows_per_card = wrap_rows(&[max_active], width).len();
    let mut frame = Vec::new();
    for job in active {
        let mut lines = wrap_rows(std::slice::from_ref(job), width);
        lines.resize(lines.len().max(rows_per_card), String::new());
        frame.extend(lines);
    }
    frame.push(String::new());
    frame.extend(panel);
    (frame.len() + 1 < usize::from(height)).then_some(frame)
}

pub(crate) fn value<T: std::fmt::Display>(data: Option<T>, unit: &str) -> String {
    data.map_or_else(|| "N/A".into(), |value| format!("{value}{unit}"))
}

fn wrap_rows(rows: &[String], width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for row in rows {
        let mut line = String::new();
        for field in row.split(" | ") {
            let field: String = field
                .chars()
                .map(|c| {
                    if matches!(c, '°' | 'А'..='я' | 'Ё' | 'ё') || (c.is_ascii() && !c.is_control())
                    {
                        c
                    } else {
                        '?'
                    }
                })
                .collect();
            if !line.is_empty() {
                if line.chars().count() + 3 + field.chars().count() <= width {
                    line.push_str(" | ");
                } else {
                    lines.push(std::mem::replace(&mut line, String::from("  ")));
                }
            }
            for c in field.chars() {
                if line.chars().count() == width {
                    lines.push(std::mem::replace(&mut line, String::from("  ")));
                }
                line.push(c);
            }
        }
        lines.push(line);
    }
    lines
}

pub(crate) fn rate_label(rate: f64) -> String {
    for (scale, unit) in [(1e9, "GH/s"), (1e6, "MH/s"), (1e3, "kH/s")] {
        if rate >= scale {
            return format!("{:.2}{unit}", rate / scale);
        }
    }
    format!("{rate:.0}H/s")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashrate_uses_the_last_ten_seconds_and_drops_to_zero_when_idle() {
        let start = Instant::now();
        let mut rate = HashrateWindow::new(start, 0);
        assert_eq!(rate.sample(start + Duration::from_secs(2), 200), 100.0);
        assert_eq!(rate.sample(start + Duration::from_secs(8), 800), 100.0);
        assert_eq!(rate.sample(start + Duration::from_secs(11), 800), 70.0);
        assert_eq!(rate.sample(start + Duration::from_secs(21), 800), 0.0);
    }

    #[test]
    fn console_wraps_without_discarding_sensor_values() {
        let rows = vec!["GPU 0 AMD Radeon RX 480 | T=70.0°C | Hot=N/A | Fan=2216RPM".into()];
        assert_eq!(
            wrap_rows(&rows, 35),
            [
                "GPU 0 AMD Radeon RX 480 | T=70.0°C",
                "  Hot=N/A | Fan=2216RPM"
            ]
        );
    }

    #[test]
    fn panel_stays_below_the_same_rows_with_one_or_two_active_cards() {
        let panel = [
            "AMD GPU | Total 320.00MH/s".into(),
            "GPU 0 | T=70.0°C".into(),
            "GPU 1 | T=68.0°C".into(),
        ];
        let job = "GPU 0 | Блок #167528 | Nonce: 4.29B | Найдено шар: 14 | Принято: 13";
        let another_job = "GPU 1 | Блок #167528 | Nonce: 134.22M | Найдено шар: 8 | Принято: 7";
        for width in [40, 80, 120] {
            let waiting =
                terminal_frame(width, 24, &[String::new(), String::new()], &panel).unwrap();
            let mining = terminal_frame(width, 24, &[job.into(), String::new()], &panel).unwrap();
            let both =
                terminal_frame(width, 24, &[job.into(), another_job.into()], &panel).unwrap();
            let wrapped_panel = wrap_rows(&panel, usize::from(width - 1));
            assert_eq!(waiting.len(), mining.len());
            assert_eq!(mining.len(), both.len());
            assert!(mining.ends_with(&wrapped_panel));
            assert!(both.ends_with(&wrapped_panel));
            assert!(mining.iter().any(|line| line.contains("Блок #167528")));
            assert!(mining.iter().any(|line| line.contains("Принято: 13")));
        }
    }
}
