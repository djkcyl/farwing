//! Profile credentials use the desktop's Secret Service. Only coordination
//! locks and the non-secret server configuration live in the data directory.
use anyhow::{Context, Result, bail};
#[cfg(feature = "controller")]
pub(crate) use keyring::Entry as UserEntry;
pub(crate) use keyring::{Entry as SecretEntry, Error as CredentialError};
use std::fs::{self, File, OpenOptions};

pub(crate) use crate::product::local_data_dir as server_directory;

pub(crate) fn credential_store_lock(filename: &str) -> Result<File> {
    let directory = crate::product::local_data_dir()?.join("locks");
    fs::create_dir_all(&directory).context("create session coordination directory")?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(filename))
        .context("open session coordination lock")?;
    lock.lock().context("lock session credential transaction")?;
    Ok(lock)
}

pub(crate) fn read_hidden(label: &str) -> Result<String> {
    use std::io::{Read as _, Write as _};
    use std::os::fd::AsRawFd as _;

    let fd = std::io::stdin().as_raw_fd();
    let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
    // tcgetattr initializes the terminal settings only on success.
    if unsafe { libc::tcgetattr(fd, original.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("Read terminal settings");
    }
    let original = unsafe { original.assume_init() };
    let mut hidden = original;
    // Handle interrupt/quit/suspend ourselves to restore echo on cancellation.
    hidden.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG);
    hidden.c_cc[libc::VMIN] = 1;
    hidden.c_cc[libc::VTIME] = 0;
    // Both tcsetattr calls use our open stdin descriptor and initialized settings.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &hidden) } != 0 {
        return Err(std::io::Error::last_os_error()).context("Disable terminal echo");
    }
    let result = (|| -> Result<String> {
        {
            let mut output = std::io::stdout().lock();
            write!(output, "{label}")?;
            output.flush()?;
        }
        let mut input = std::io::stdin().lock();
        let mut password = Vec::new();
        let key = |index, byte| original.c_cc[index] != 0 && original.c_cc[index] == byte;
        loop {
            let mut byte = [0];
            input.read_exact(&mut byte).context("Read password")?;
            let [byte] = byte;
            if matches!(byte, b'\n' | b'\r') {
                break;
            }
            if key(libc::VINTR, byte)
                || key(libc::VQUIT, byte)
                || key(libc::VSUSP, byte)
                || key(libc::VEOF, byte)
            {
                bail!("Password entry cancelled");
            }
            if key(libc::VERASE, byte) {
                let start = password.iter().rposition(|&byte| byte & 0xc0 != 0x80);
                password.truncate(start.unwrap_or(0));
            } else if key(libc::VKILL, byte) {
                password.clear();
            } else {
                password.push(byte);
            }
        }
        String::from_utf8(password).context("Password is not valid UTF-8")
    })();
    if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &original) } != 0 {
        return Err(std::io::Error::last_os_error()).context("Restore terminal settings");
    }
    println!();
    result
}
