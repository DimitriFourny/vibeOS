//! sshd's log. Lines about authenticated connections are always written; lines about
//! connections that never authenticated (ends, drops, refused keys) are rate-limited, so a
//! flood of connections cannot flood the log: at most [`SHOWN`] per minute, the rest counted
//! and reported in one line when the minute is over.

use core::fmt;

use vibe_rt::println;
use vibe_rt::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);
const SHOWN: u32 = 20;

#[derive(Default)]
pub struct Log {
    window: Option<Instant>,
    shown: u32,
    suppressed: u32,
}

impl Log {
    /// A line about a connection that is not authenticated.
    pub fn preauth(&mut self, line: fmt::Arguments<'_>) {
        self.tick();
        if self.window.is_none() {
            self.window = Some(Instant::now());
        }
        if self.shown < SHOWN {
            self.shown += 1;
            println!("{}", line);
        } else {
            self.suppressed += 1;
        }
    }

    /// Ends the window when it is over (reporting what was not shown).
    pub fn tick(&mut self) {
        if let Some(start) = self.window
            && start.elapsed() >= WINDOW
        {
            if self.suppressed > 0 {
                println!(
                    "sshd: {} more lines about unauthenticated connections not shown",
                    self.suppressed
                );
            }
            *self = Log::default();
        }
    }

    /// When [`Log::tick`] has something to report.
    pub fn deadline(&self) -> Option<Instant> {
        self.window
            .filter(|_| self.suppressed > 0)
            .map(|start| start + WINDOW)
    }
}
