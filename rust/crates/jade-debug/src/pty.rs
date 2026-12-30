//! A pseudo-terminal for the program when the caller gives none.
//!
//! lldb sends its own stdin to the program while the program runs, except when
//! the program has its own terminal device. Then `process interrupt` and the
//! marker comments would go to the program and not to lldb. A terminal of the
//! driver prevents that, and it keeps the text of the program apart from the
//! text of lldb.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use tokio::io::unix::AsyncFd;
use tokio::io::Interest;

use crate::stream::Utf8Stream;

/// The size of the terminal that the program sees.
const ROWS: u16 = 24;
const COLS: u16 = 120;

/// The largest text that one [`Pty::drain`] reads. A child of a stopped program
/// can continue to write.
const DRAIN_LIMIT: usize = 4 * 1024 * 1024;

pub(crate) struct Pty {
    master: AsyncFd<OwnedFd>,
    /// Stays open, so the text of the program is not lost when the program
    /// closes its last descriptor.
    _slave: OwnedFd,
    path: String,
    chunk: Vec<u8>,
    decoder: Utf8Stream,
}

impl Pty {
    pub(crate) fn open() -> io::Result<Self> {
        let (mut master, mut slave) = (-1, -1);
        let mut name = [0 as libc::c_char; 128];
        let mut size = libc::winsize {
            ws_row: ROWS,
            ws_col: COLS,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: all pointers are valid for the call. `name` is larger than
        // the longest name of a terminal device.
        check(unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                name.as_mut_ptr(),
                std::ptr::null_mut(),
                &mut size,
            )
        })?;
        // SAFETY: `openpty` gave two new descriptors that no other code owns,
        // and a name with a zero at its end.
        let (master, slave, path) = unsafe {
            (
                OwnedFd::from_raw_fd(master),
                OwnedFd::from_raw_fd(slave),
                CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned(),
            )
        };
        // SAFETY: the descriptors are open, and `modes` is valid for the calls.
        unsafe {
            for fd in [&master, &slave] {
                check(libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC))?;
            }
            check(libc::fcntl(
                master.as_raw_fd(),
                libc::F_SETFL,
                libc::O_NONBLOCK,
            ))?;
            let mut modes: libc::termios = std::mem::zeroed();
            check(libc::tcgetattr(slave.as_raw_fd(), &mut modes))?;
            // The text must arrive as the program wrote it: no `\r` before `\n`.
            modes.c_oflag &= !libc::OPOST;
            modes.c_lflag &= !libc::ECHO;
            check(libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &modes))?;
        }
        Ok(Pty {
            master: AsyncFd::with_interest(master, Interest::READABLE)?,
            _slave: slave,
            path,
            chunk: vec![0; 64 * 1024],
            decoder: Utf8Stream::default(),
        })
    }

    /// The path of the device for the program.
    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    /// Wait for text of the program. The future is safe to cancel.
    pub(crate) async fn read(&mut self) -> io::Result<String> {
        loop {
            let mut guard = self.master.readable().await?;
            if let Ok(count) = guard.try_io(|fd| read_fd(fd.get_ref(), &mut self.chunk)) {
                return Ok(self.decoder.push(&self.chunk[..count?]));
            }
        }
    }

    /// The text that the program wrote before this call.
    pub(crate) fn drain(&mut self) -> String {
        let mut text = String::new();
        while text.len() < DRAIN_LIMIT {
            match read_fd(self.master.get_ref(), &mut self.chunk) {
                Ok(count) if count > 0 => text.push_str(&self.decoder.push(&self.chunk[..count])),
                _ => break,
            }
        }
        text
    }

    /// The last text, with the bytes that are not a full code point.
    pub(crate) fn finish(&mut self) -> String {
        self.drain() + &self.decoder.finish()
    }
}

fn check(status: libc::c_int) -> io::Result<()> {
    if status == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn read_fd(fd: &OwnedFd, buffer: &mut [u8]) -> io::Result<usize> {
    // SAFETY: the descriptor is open, and `buffer` is valid for its length.
    let count = unsafe { libc::read(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
    usize::try_from(count).map_err(|_| io::Error::last_os_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[tokio::test]
    async fn the_text_of_the_program_arrives_unchanged() {
        let mut pty = Pty::open().unwrap();
        let mut device = std::fs::OpenOptions::new()
            .write(true)
            .open(pty.path())
            .unwrap();
        device.write_all("one\ntwo €\n".as_bytes()).unwrap();
        assert_eq!(pty.read().await.unwrap(), "one\ntwo €\n");
        assert_eq!(pty.drain(), "");
        device.write_all(b"three").unwrap();
        drop(device);
        assert_eq!(pty.finish(), "three");
    }
}
