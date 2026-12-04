//! The one place a whitelisted `account_dht …` / `account_relay …` line is written. It goes to
//! the given writer (stderr in the app) unchanged and to the `log` facade, which reaches logcat
//! on Android through the logger the app installs. Without a logger the facade drops it, so the
//! desktop output is the writer's alone.

use std::io::Write;

pub(crate) const LOG_TARGET: &str = "chat_account";

/// Writes `line` and a newline to `output`, ignoring a failed write, and logs `line` at `info`.
pub(crate) fn emit(output: &mut impl Write, line: std::fmt::Arguments<'_>) {
    let _ = writeln!(output, "{line}");
    log::info!(target: LOG_TARGET, "{line}");
}

/// Every `(level, target, message)` logged under `LOG_TARGET` since the first call, which
/// installs the capturing logger.
#[cfg(test)]
pub(crate) fn logged() -> Vec<(log::Level, String, String)> {
    use std::sync::{Mutex, OnceLock, PoisonError};

    struct Capture(Mutex<Vec<(log::Level, String, String)>>);

    impl log::Log for Capture {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.target() == LOG_TARGET
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                self.0.lock().unwrap_or_else(PoisonError::into_inner).push((
                    record.level(),
                    record.target().to_owned(),
                    record.args().to_string(),
                ));
            }
        }

        fn flush(&self) {}
    }

    static CAPTURE: Capture = Capture(Mutex::new(Vec::new()));
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        log::set_logger(&CAPTURE).expect("no other logger in the chat_core lib tests");
        log::set_max_level(log::LevelFilter::Info);
    });
    CAPTURE.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

#[cfg(test)]
mod tests {
    use log::Level;

    use super::*;

    #[test]
    fn a_line_goes_to_the_writer_and_the_log_facade_unchanged() {
        logged();
        let mut buf = Vec::new();
        emit(
            &mut buf,
            format_args!("account_dht publish outcome=weak stored_nodes=1"),
        );
        assert_eq!(buf, b"account_dht publish outcome=weak stored_nodes=1\n");
        assert!(logged().contains(&(
            Level::Info,
            "chat_account".to_owned(),
            "account_dht publish outcome=weak stored_nodes=1".to_owned()
        )));
    }
}
