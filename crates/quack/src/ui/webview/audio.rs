// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! PCM from quack-web's clocked GStreamer sink, through the same speaker gate as all Quack audio.

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use audio::{Player, Stream, StreamFormat};

const PCM: StreamFormat = StreamFormat {
    rate: 48_000,
    width: 2,
    channels: 2,
};
const MAX_PACKET: usize = 4096;
const MAX_QUEUED: Duration = Duration::from_millis(120);

#[derive(Debug)]
pub struct WebAudio {
    path: PathBuf,
    session: Mutex<Session>,
}

#[derive(Default)]
struct Session {
    enabled: bool,
    stream: Option<Stream>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl WebAudio {
    pub fn start(path: &Path, player: Player) -> io::Result<Arc<Self>> {
        if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket()) {
            match UnixDatagram::unbound()?.connect(path) {
                Ok(()) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "web audio already running",
                    ));
                }
                Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(path)?
                }
                Err(err) => return Err(err),
            }
        }
        let socket = UnixDatagram::bind(path)?;
        if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o660)) {
            let _ = fs::remove_file(path);
            return Err(err);
        }
        let relay = Arc::new(Self {
            path: path.to_owned(),
            session: Mutex::new(Session::default()),
        });
        socket.set_read_timeout(Some(Duration::from_millis(150)))?;
        let owner = Arc::downgrade(&relay);
        std::thread::Builder::new()
            .name("web-audio".into())
            .spawn(move || {
                let mut buffer = [0; MAX_PACKET + 1];
                loop {
                    let data = socket.recv(&mut buffer);
                    let Some(relay) = owner.upgrade() else { break };
                    match data {
                        Ok(size) if size != 0 && size <= MAX_PACKET && size % 4 == 0 => {
                            let mut session = relay.session.lock().unwrap();
                            if session.enabled {
                                let stream = session
                                    .stream
                                    .get_or_insert_with(|| player.open_stream(PCM));
                                if stream.queued() < MAX_QUEUED {
                                    let _ = stream.push(&buffer[..size]);
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(err)
                            if matches!(
                                err.kind(),
                                io::ErrorKind::WouldBlock
                                    | io::ErrorKind::TimedOut
                                    | io::ErrorKind::Interrupted
                            ) => {}
                        Err(err) => {
                            log::warn!("web audio receiver: {err}");
                            relay.enable(false);
                            break;
                        }
                    }
                }
            })?;
        Ok(relay)
    }

    pub fn enable(&self, enabled: bool) {
        let mut session = self.session.lock().unwrap();
        session.enabled = enabled;
        if !enabled && let Some(stream) = session.stream.take() {
            stream.abort();
        }
    }
}

impl Drop for WebAudio {
    fn drop(&mut self) {
        self.enable(false);
        let _ = fs::remove_file(&self.path);
    }
}
