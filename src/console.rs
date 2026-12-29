//! Foreground interrupts and writing bytes of unknown encoding to stdout.
//!
//! Into a file or a pipe they go unchanged. A terminal gets text: the Windows console accepts only
//! UTF-8 from std, so anything else is shown as replacement characters.

use std::io::{self, IsTerminal, Write};

/// Install just before spawning the foreground program. This CLI process exits after
/// waiting for it. Ctrl+C goes to both processes; only the child decides when to exit.
#[cfg(unix)]
pub(crate) fn keep_waiting_on_interrupt() -> io::Result<()> {
    // A caught signal (unlike SIG_IGN) reverts to its default disposition on exec.
    extern "C" fn caught(_: libc::c_int) {}
    // SAFETY: the handler has the required ABI, touches no state and calls no functions.
    let previous = unsafe { libc::signal(libc::SIGINT, caught as *const () as libc::sighandler_t) };
    if previous == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn keep_waiting_on_interrupt() -> io::Result<()> {
    use windows_sys::Win32::System::Console::{CTRL_C_EVENT, SetConsoleCtrlHandler};

    // A real handler is local to this process. The NULL handler's ignore flag is inherited.
    unsafe extern "system" fn caught(event: u32) -> i32 {
        i32::from(event == CTRL_C_EVENT)
    }
    // SAFETY: the callback lives for the rest of the process and uses no shared state.
    if unsafe { SetConsoleCtrlHandler(Some(caught), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// While it lives, Ctrl+C and a polite request to end (`SIGINT`, `SIGTERM`, `SIGHUP`) are only noted, so
/// that we can end what we have started. Released, the first of them does what it would have done.
/// Nothing on Windows: Job Objects end what we have started, however we end.
pub(crate) struct HeldSignals {
    /// What each did before, for those that are held.
    #[cfg(unix)]
    before: Vec<(libc::c_int, libc::sigaction)>,
}

#[cfg(unix)]
mod held {
    use std::sync::atomic::{AtomicI32, Ordering};

    pub(super) static CAUGHT: AtomicI32 = AtomicI32::new(0);

    /// Only what is allowed in a signal handler.
    pub(super) extern "C" fn note(signal: libc::c_int) {
        let _ = CAUGHT.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
    }
}

#[cfg(unix)]
impl HeldSignals {
    pub(crate) fn hold() -> HeldSignals {
        let note = held::note as *const () as libc::sighandler_t;
        let mut before = Vec::new();
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: plain data for which zeroes are valid, and system calls that get pointers to it.
            // The handler only sets an atomic. On exec it reverts to the default.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(signal, std::ptr::null(), &mut old) != 0
                    // Ignored, by `nohup` for example: that stays so.
                    || old.sa_sigaction == libc::SIG_IGN
                    // Held by somebody else in this process, a test.
                    || old.sa_sigaction == note
                {
                    continue;
                }
                let mut new: libc::sigaction = std::mem::zeroed();
                new.sa_sigaction = note;
                new.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut new.sa_mask);
                if libc::sigaction(signal, &new, std::ptr::null_mut()) == 0 {
                    before.push((signal, old));
                }
            }
        }
        HeldSignals { before }
    }

    /// Does not return if one was caught, unless somebody handles it.
    pub(crate) fn release(self) {}

    /// Whether we are to end.
    pub(crate) fn caught(&self) -> bool {
        held::CAUGHT.load(std::sync::atomic::Ordering::Relaxed) != 0
    }
}

#[cfg(unix)]
impl Drop for HeldSignals {
    fn drop(&mut self) {
        for (signal, old) in &self.before {
            // SAFETY: puts back what the system gave us.
            unsafe { libc::sigaction(*signal, old, std::ptr::null_mut()) };
        }
        let caught = held::CAUGHT.swap(0, std::sync::atomic::Ordering::Relaxed);
        if caught != 0 {
            // SAFETY: plain call. Whoever waits for us sees the signal, as if it had not been held.
            unsafe { libc::raise(caught) };
        }
    }
}

#[cfg(windows)]
impl HeldSignals {
    pub(crate) fn hold() -> HeldSignals {
        HeldSignals {}
    }

    pub(crate) fn release(self) {}

    pub(crate) fn caught(&self) -> bool {
        false
    }
}

pub(crate) struct Output {
    out: Box<dyn Write>,
    /// Set for a terminal.
    decoder: Option<Decoder>,
}

impl Output {
    pub(crate) fn stdout() -> Output {
        let out = io::stdout();
        Output {
            decoder: out.is_terminal().then(Decoder::default),
            out: Box::new(out),
        }
    }

    /// Writes `bytes` and passes them on at once, for whoever watches a followed log.
    pub(crate) fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.decoder {
            Some(decoder) => self.out.write_all(decoder.push(bytes).as_bytes())?,
            None => self.out.write_all(bytes)?,
        }
        self.out.flush()
    }

    /// After the last byte.
    pub(crate) fn finish(&mut self) -> io::Result<()> {
        if let Some(decoder) = &mut self.decoder {
            self.out.write_all(decoder.finish().as_bytes())?;
        }
        self.out.flush()
    }
}

/// Lossy UTF-8 that arrives in pieces: a character split between two of them is kept whole.
#[derive(Default)]
struct Decoder {
    /// The beginning of a character.
    pending: Vec<u8>,
}

impl Decoder {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::new();
        let mut rest = &self.pending[..];
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    text.push_str(valid);
                    rest = &[];
                    break;
                }
                Err(e) => {
                    let (valid, bad) = rest.split_at(e.valid_up_to());
                    text.push_str(std::str::from_utf8(valid).expect("checked"));
                    match e.error_len() {
                        Some(len) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = &bad[len..];
                        }
                        None => {
                            rest = bad;
                            break;
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        text
    }

    fn finish(&mut self) -> String {
        let rest = std::mem::take(&mut self.pending);
        String::from_utf8_lossy(&rest).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_split_between_pieces_is_whole() {
        let bytes = "a\u{e9}\u{20ac}\u{1f600}z".as_bytes();
        let mut decoder = Decoder::default();
        let mut text: String = bytes.iter().map(|&b| decoder.push(&[b])).collect();
        text += &decoder.finish();
        assert_eq!(text, "a\u{e9}\u{20ac}\u{1f600}z");
    }

    #[test]
    fn invalid_bytes_are_replaced() {
        let mut decoder = Decoder::default();
        assert_eq!(decoder.push(b"a\xffb\xe2\x82"), "a\u{fffd}b");
        assert_eq!(decoder.push(b"x"), "\u{fffd}x");
        assert_eq!(decoder.push(b"\xe2"), "");
        assert_eq!(decoder.finish(), "\u{fffd}");
    }
}
