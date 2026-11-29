//! A closed stdout (`bot status | head -1`) ends a client command quietly.
//!
//! Rust already ignores SIGPIPE, so a write to a closed pipe is an `EPIPE` /
//! `ERROR_NO_DATA` error rather than a signal, and `println!` turns that error
//! into a panic. The process-wide `SIGPIPE = SIG_DFL` shortcut is deliberately
//! not used: it would also kill `bot serve`, `bot mcp serve` and the host when a
//! child's pipe dies. Instead only output written through [`ClientStdout`] (the
//! client commands) or [`line`] (the local commands) is pipe-aware, on every
//! platform alike.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

/// Set once a pipe-aware writer saw the reader go away.
static STDOUT_CLOSED: AtomicBool = AtomicBool::new(false);

fn note(error: &io::Error) {
    if error.kind() == io::ErrorKind::BrokenPipe {
        STDOUT_CLOSED.store(true, Ordering::Relaxed);
    }
}

/// Stdout for client commands: a `BrokenPipe` is recorded so `main` can exit quietly.
pub struct PipeAware<W: Write>(pub W);

/// The locked process stdout, pipe-aware.
pub type ClientStdout = PipeAware<io::StdoutLock<'static>>;

/// Lock stdout for a client command.
#[must_use]
pub fn client_stdout() -> ClientStdout {
    PipeAware(io::stdout().lock())
}

impl<W: Write> Write for PipeAware<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf).inspect_err(note)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush().inspect_err(note)
    }
}

/// Write one line to `out`, never panicking. A closed pipe is recorded and the
/// output dropped; any other failure is reported once on stderr.
pub fn line_to(out: &mut dyn Write, args: std::fmt::Arguments<'_>) {
    if let Err(error) = out.write_fmt(args).and_then(|()| out.write_all(b"\n")) {
        note(&error);
        if error.kind() != io::ErrorKind::BrokenPipe {
            eprintln!("error: cannot write to stdout: {error}");
        }
    }
}

/// `println!` that does not panic when stdout is a closed pipe.
pub fn line(args: std::fmt::Arguments<'_>) {
    line_to(&mut io::stdout().lock(), args);
}

/// Whether `error` is just stdout going away under a client command: the exit
/// is then silent and successful (the reader has what it wanted).
#[must_use]
pub fn is_quiet_exit(error: &(dyn std::error::Error + 'static)) -> bool {
    STDOUT_CLOSED.load(Ordering::Relaxed)
        && error
            .downcast_ref::<io::Error>()
            .is_some_and(|io| io.kind() == io::ErrorKind::BrokenPipe)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Closed;
    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    struct Full;
    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("disk full"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// One test, because the flag is process-wide.
    #[test]
    fn a_closed_pipe_is_quiet_only_after_a_pipe_aware_writer_saw_it() {
        let broken: Box<dyn std::error::Error> =
            Box::new(io::Error::from(io::ErrorKind::BrokenPipe));
        // A BrokenPipe from anywhere else (e.g. a child's pipe) is a real error.
        assert!(!is_quiet_exit(&*broken));

        // Writing through the wrapper reports the error and records it.
        let mut out = PipeAware(Closed);
        let error = writeln!(out, "x").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(is_quiet_exit(&*broken));

        // Only a broken pipe is quiet: other errors keep their message and code.
        let other: Box<dyn std::error::Error> = Box::new(io::Error::other("boom"));
        assert!(!is_quiet_exit(&*other));

        // `println!` replacement: neither a closed pipe nor a failing sink panics.
        line_to(&mut Closed, format_args!("a {}", 1));
        line_to(&mut Full, format_args!("b"));
    }
}
