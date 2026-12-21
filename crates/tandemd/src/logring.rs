//! Recent warnings and errors kept in memory for the diagnostics view (SPEC §11.4). `main`
//! installs [`layer`] next to the stderr formatter; library users (tests, benches) that do not
//! simply get an empty tail.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

/// Lines kept; older ones fall off.
pub const CAPACITY: usize = 200;
/// A single line is cut at this many bytes.
const MAX_LINE: usize = 1_000;

static RING: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// Appends one line (also used by tests).
pub fn push(line: String) {
    let mut ring = RING.lock().unwrap_or_else(PoisonError::into_inner);
    if ring.len() == CAPACITY {
        ring.pop_front();
    }
    ring.push_back(line);
}

/// The newest `n` lines, oldest first.
pub fn tail(n: usize) -> Vec<String> {
    let ring = RING.lock().unwrap_or_else(PoisonError::into_inner);
    ring.iter()
        .skip(ring.len().saturating_sub(n))
        .cloned()
        .collect()
}

/// Records WARN and ERROR events.
pub fn layer<S: Subscriber>() -> impl Layer<S> {
    RingLayer
}

struct RingLayer;

struct Fields(String);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, " {value:?}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            let _ = write!(self.0, " {value}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
}

impl<S: Subscriber> Layer<S> for RingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let level = *event.metadata().level();
        if level > Level::WARN {
            return;
        }
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut fields = Fields(format!("{secs} {level} {}:", event.metadata().target()));
        event.record(&mut fields);
        let mut line = fields.0;
        if line.len() > MAX_LINE {
            let mut end = MAX_LINE;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
        }
        push(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn keeps_warnings_and_errors_only() {
        let subscriber = tracing_subscriber::registry().with(layer());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("not kept");
            tracing::warn!(port = 7, "ring test warning");
            tracing::error!("ring test error");
        });
        let lines = tail(CAPACITY);
        assert!(lines.iter().any(|l| l.contains("WARN")
            && l.contains("ring test warning")
            && l.contains("port=7")));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("ERROR") && l.contains("ring test error"))
        );
        assert!(!lines.iter().any(|l| l.contains("not kept")));
    }
}
