//! Log output: text or JSON on stdout, with priorities for the systemd journal.

use std::fmt;
use std::fs;
use std::os::unix::fs::MetadataExt;

use serde::Deserialize;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::registry::LookupSpan;

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Text,
    Json,
}

/// Sends all logs to stdout. Call only once.
pub fn init(level: Level, format: LogFormat) {
    let stream = std::env::var("JOURNAL_STREAM").ok();
    let priorities = stream.is_some_and(|stream| is_stdout(&stream));
    let subscriber = subscriber(level, format, priorities, std::io::stdout);
    tracing::subscriber::set_global_default(subscriber).expect("called only once");
}

fn subscriber<W>(
    level: Level,
    format: LogFormat,
    priorities: bool,
    writer: W,
) -> Box<dyn Subscriber + Send + Sync>
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    let builder = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .with_writer(writer);
    match format {
        LogFormat::Text => Box::new(
            builder
                .map_event_format(|inner| WithPriority { inner, priorities })
                .finish(),
        ),
        LogFormat::Json => Box::new(
            builder
                .json()
                .flatten_event(true)
                .with_current_span(false)
                .with_span_list(false)
                .map_event_format(|inner| WithPriority { inner, priorities })
                .finish(),
        ),
    }
}

/// Whether `stream`, the value of `JOURNAL_STREAM`, is this process's stdout.
///
/// Child processes inherit the variable even if their output goes elsewhere.
fn is_stdout(stream: &str) -> bool {
    fs::metadata("/dev/stdout")
        .is_ok_and(|stdout| stream == format!("{}:{}", stdout.dev(), stdout.ino()))
}

/// Starts each line with the priority that journald reads and removes, such as `<4>`.
struct WithPriority<F> {
    inner: F,
    priorities: bool,
}

impl<S, N, F> FormatEvent<S, N> for WithPriority<F>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
    F: FormatEvent<S, N>,
{
    fn format_event(
        &self,
        context: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        if self.priorities {
            write!(writer, "<{}>", priority(*event.metadata().level()))?;
        }
        self.inner.format_event(context, writer, event)
    }
}

/// The syslog priority of a level.
fn priority(level: Level) -> u8 {
    match level {
        Level::ERROR => 3,
        Level::WARN => 4,
        Level::INFO => 6,
        Level::DEBUG | Level::TRACE => 7,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek};

    use tracing::{error, info, warn};

    use super::*;

    fn output(format: LogFormat, priorities: bool) -> String {
        let mut file = tempfile::tempfile().unwrap();
        let writer = file.try_clone().unwrap();
        let subscriber = subscriber(Level::INFO, format, priorities, writer);
        tracing::subscriber::with_default(subscriber, || {
            error!("first");
            warn!(backend = "10.0.0.1:6443", "second");
            info!("third");
            tracing::debug!("hidden");
        });
        let mut output = String::new();
        file.rewind().unwrap();
        file.read_to_string(&mut output).unwrap();
        output
    }

    #[test]
    fn starts_lines_with_the_priority() {
        for format in [LogFormat::Text, LogFormat::Json] {
            let output = output(format, true);
            let priorities: Vec<_> = output.lines().map(|line| &line[..3]).collect();
            assert_eq!(priorities, ["<3>", "<4>", "<6>"], "{format:?}");
        }
    }

    #[test]
    fn writes_text() {
        let output = output(LogFormat::Text, false);
        let line = output.lines().nth(1).unwrap();
        assert!(!line.starts_with('<'), "{line}");
        assert!(line.ends_with("second backend=\"10.0.0.1:6443\""), "{line}");
    }

    #[test]
    fn writes_json() {
        let output = output(LogFormat::Json, false);
        let line: serde_json::Value = serde_json::from_str(output.lines().nth(1).unwrap()).unwrap();
        assert_eq!(line["level"], "WARN");
        assert_eq!(line["message"], "second");
        assert_eq!(line["backend"], "10.0.0.1:6443");
        assert!(line["timestamp"].is_string());
    }
}
