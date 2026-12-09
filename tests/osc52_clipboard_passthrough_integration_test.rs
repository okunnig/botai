//! OSC 52 clipboard writes from a child session reach the host terminal (issue #72).

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use botai::session::{ProjectSession, PtyConfig, PtySession, SessionRegistry, VtScreen};
use botai::tui::app::TuiApp;

/// In-memory `Write` sink shared with the test so written host bytes can be inspected.
#[derive(Clone, Default)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn test_osc52_copy_from_child_session_reaches_host_terminal() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // "botai" in base64. The child lingers briefly so its output is read before it exits.
    #[cfg(windows)]
    let (cmd, args) = (
        "powershell.exe",
        vec![
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::Out.Write([char]27 + ']52;c;Ym90YWk=' + [char]7); Start-Sleep -Milliseconds 500",
        ],
    );
    #[cfg(not(windows))]
    let (cmd, args) = (
        "sh",
        vec!["-c", "printf '\\033]52;c;Ym90YWk=\\007'; sleep 0.5"],
    );

    let mut registry = SessionRegistry::new();
    let config = PtyConfig::new(cmd, tmp.path()).with_args(args);
    let pty = PtySession::spawn(config).expect("spawn child");
    registry
        .add(
            ProjectSession::new("proj-osc52", "ws", "mock"),
            pty,
            VtScreen::new(80, 24),
        )
        .expect("register session");

    let mut app = TuiApp::new(registry);
    let sink = SharedBuf::default();
    app.host_writer = Some(Box::new(sink.clone()));

    let expected = b"\x1b]52;c;Ym90YWk=\x07";
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        app.process_pty_streams();
        app.flush_host_output();
        if sink
            .0
            .lock()
            .unwrap()
            .windows(expected.len())
            .any(|w| w == expected)
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "OSC 52 never reached the host writer: {:?}",
        String::from_utf8_lossy(&sink.0.lock().unwrap())
    );
}
