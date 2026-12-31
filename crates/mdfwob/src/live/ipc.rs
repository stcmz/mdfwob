//! JSON lines over a named pipe (Windows) or a Unix socket, open to the current user only.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use interprocess::local_socket::{Listener, ListenerOptions, Name, Stream, prelude::*};
use serde::{Serialize, de::DeserializeOwned};

/// `~/.mdfwob`: the daemon's log, and its socket on Unix.
pub fn home() -> Result<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .context("no home directory")?;
    let dir = PathBuf::from(home).join(".mdfwob");
    if !dir.exists() {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(dir)
}

#[cfg(windows)]
fn name(id: &str) -> Result<Name<'static>> {
    use interprocess::local_socket::GenericNamespaced;
    // Pipe names are machine-wide, so the user is part of it.
    let user: String = std::env::var("USERNAME")
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    Ok(format!("mdfwob-{user}-{id}").to_ns_name::<GenericNamespaced>()?)
}

#[cfg(not(windows))]
fn name(id: &str) -> Result<Name<'static>> {
    use interprocess::local_socket::GenericFilePath;
    Ok(home()?
        .join(format!("{id}.sock"))
        .to_fs_name::<GenericFilePath>()?)
}

pub fn listen(id: &str) -> Result<Listener> {
    let options = ListenerOptions::new().name(name(id)?).try_overwrite(true);
    #[cfg(windows)]
    let options = {
        use interprocess::os::windows::local_socket::ListenerOptionsExt;
        use interprocess::os::windows::security_descriptor::SecurityDescriptor;
        // The owner and the system, nobody else. The default would let every user read.
        let only_us = widestring::u16cstr!("D:P(A;;GA;;;OW)(A;;GA;;;SY)");
        options.security_descriptor(SecurityDescriptor::deserialize(only_us)?)
    };
    options
        .create_sync()
        .context("opening the local socket for other mdfwob processes")
}

/// One side of a connection.
pub struct Line {
    stream: BufReader<Stream>,
}

impl Line {
    pub fn new(stream: Stream) -> Self {
        Self {
            stream: BufReader::new(stream),
        }
    }

    /// `None` when nobody is listening.
    pub fn connect(id: &str) -> Option<Self> {
        Stream::connect(name(id).ok()?).ok().map(Self::new)
    }

    pub fn send(&mut self, message: &impl Serialize) -> Result<()> {
        let mut line = serde_json::to_string(message)?;
        line.push('\n');
        let stream = self.stream.get_mut();
        stream.write_all(line.as_bytes())?;
        stream.flush()?;
        Ok(())
    }

    /// `None` when the other side hung up.
    pub fn receive<T: DeserializeOwned>(&mut self) -> Result<Option<T>> {
        let mut line = String::new();
        if self.stream.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        Ok(Some(serde_json::from_str(&line)?))
    }

    pub fn ask<T: DeserializeOwned>(&mut self, message: &impl Serialize) -> Result<T> {
        self.send(message)?;
        match self.receive()? {
            Some(reply) => Ok(reply),
            None => bail!("`mdfwob serve` stopped"),
        }
    }
}
