//! What every crate of intact needs: Go's JSON rules, the outgoing HTTP client and small helpers.

/// `eprintln!` ends the process when the log is on a full disk or its reader is gone. A lost line must not.
/// The line starts with the date, as the Go build writes it.
#[macro_export]
macro_rules! log {
    ($($line:tt)*) => { $crate::log_line(format_args!($($line)*)) };
}

pub fn log_line(line: std::fmt::Arguments<'_>) {
    let now = jiff::ZonedDateTime::now().strftime("%Y/%m/%d %H:%M:%S");
    let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{now} {line}\n"));
}

pub mod gojson;
pub mod net;
pub mod util;
