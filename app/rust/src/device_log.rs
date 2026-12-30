//! What the app writes to the phone's log (logcat, oslog): our own lines from `info` up, and of
//! the libraries that something went wrong and where. Their text is left out, because it carries
//! addresses and keys even at `warn` and `error` (pkarr names the account's public key).

use log::{LevelFilter, Log, Metadata, Record};

/// Sets up the log and the panic backtraces. Windows and Linux get no logger.
pub(crate) fn init() {
    #[cfg(target_os = "android")]
    install(android_logger::AndroidLogger::default());
    #[cfg(any(target_os = "ios", target_os = "macos"))]
    install(oslog::OsLogger::new("frb_user"));
    // Its own logger, which takes everything, comes second and is refused.
    flutter_rust_bridge::setup_default_user_utils();
    // After the call above, which raises the level to `trace` on iOS even so.
    log::set_max_level(LevelFilter::Info);
}

/// Does nothing if there is a logger already.
fn install(logger: impl Log + 'static) {
    let _ = log::set_boxed_logger(Box::new(DeviceLog(logger)));
}

struct DeviceLog<L>(L);

/// The targets of our crates, such as `chat_account`.
fn is_ours(target: &str) -> bool {
    target.starts_with("chat_")
}

impl<L: Log> Log for DeviceLog<L> {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let limit = if is_ours(metadata.target()) {
            LevelFilter::Info
        } else {
            LevelFilter::Warn
        };
        metadata.level() <= limit && self.0.enabled(metadata)
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        if is_ours(record.target()) {
            return self.0.log(record);
        }
        let module = record.module_path().unwrap_or(record.target());
        let line = record.line().unwrap_or(0);
        self.0.log(
            &Record::builder()
                .metadata(record.metadata().clone())
                .module_path(Some(module))
                .args(format_args!("{module}:{line}"))
                .build(),
        );
    }

    fn flush(&self) {
        self.0.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use log::Level;

    use super::*;

    static LINES: Mutex<Vec<(Level, String, String)>> = Mutex::new(Vec::new());

    /// Stands in for logcat and takes everything.
    struct Phone;

    impl Log for Phone {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &Record<'_>) {
            LINES.lock().unwrap().push((
                record.level(),
                record.target().to_owned(),
                record.args().to_string(),
            ));
        }

        fn flush(&self) {}
    }

    #[test]
    fn a_library_is_quiet_after_init_and_our_own_line_stays() {
        const LIBRARY: &str = "noq_proto::device_log_test";
        const OURS: &str = "chat_account";
        const SECRET: &str = "192.0.2.7:4433";
        install(Phone);
        // flutter_rust_bridge leaves this level on a phone. It sets none on the PC.
        log::set_max_level(LevelFilter::Trace);

        init();
        assert_eq!(log::max_level(), LevelFilter::Info);

        for level in [Level::Trace, Level::Debug, Level::Info] {
            assert!(!log::log_enabled!(target: LIBRARY, level), "{level}");
            log::log!(target: LIBRARY, level, "to {SECRET}");
        }
        for level in [Level::Warn, Level::Error] {
            assert!(log::log_enabled!(target: LIBRARY, level), "{level}");
        }
        let line = line!() + 1;
        log::warn!(target: LIBRARY, "from {SECRET}");
        log::info!(target: OURS, "account_dht lookup started");
        log::debug!(target: OURS, "too much");

        // Other tests of this binary may run a core at the same time.
        let mut lines = LINES.lock().unwrap().clone();
        lines.retain(|(_, target, _)| target == LIBRARY || target == OURS);
        assert_eq!(
            lines,
            [
                (
                    Level::Warn,
                    LIBRARY.to_owned(),
                    format!("{}:{line}", module_path!())
                ),
                (
                    Level::Info,
                    OURS.to_owned(),
                    "account_dht lookup started".to_owned()
                ),
            ]
        );
    }
}
