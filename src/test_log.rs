//! What the program logs while its tests run. They run at the same time and share this log, so look only for
//! lines with a text that no other test uses, such as the ID of a volume with a name of its own.

use std::io;
use std::sync::{Mutex, Once};

static LOG: Mutex<Vec<u8>> = Mutex::new(Vec::new());

struct LogWriter;

impl io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        LOG.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Must have returned before the agent or the controller logs anything in any test. If a thread reaches a log line
/// while another one is still in here, `tracing` can take that line for unwanted until the program ends.
pub fn start() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        let log = tracing_subscriber::fmt().with_ansi(false);
        log.with_writer(|| LogWriter).init();
    });
}

pub fn lines_with(text: &str) -> Vec<String> {
    let log = String::from_utf8(LOG.lock().unwrap().clone()).unwrap();
    let lines = log.lines().filter(|line| line.contains(text));
    lines.map(str::to_string).collect()
}
