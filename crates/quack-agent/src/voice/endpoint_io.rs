// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Admit a cancellable voice frame at the transport's first accepted byte.
//! The WebSocket encoder can buffer the frame even when its own sink reports ready.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::oneshot;

use super::{PcmUplinkBatcher, VoiceFrameAuthorizer};

pub(super) struct PendingAudio {
    pcm: Vec<u8>,
    uplink: Arc<Mutex<PcmUplinkBatcher>>,
}

impl PendingAudio {
    pub(super) fn new(pcm: Vec<u8>, uplink: Arc<Mutex<PcmUplinkBatcher>>) -> Self {
        Self { pcm, uplink }
    }

    pub(super) fn samples(&self) -> &[u8] {
        &self.pcm
    }

    fn admit(&mut self) {
        self.pcm.clear();
    }
}

impl Drop for PendingAudio {
    fn drop(&mut self) {
        if !self.pcm.is_empty() {
            let mut uplink = self.uplink.lock().unwrap();
            self.pcm.append(&mut uplink.buf);
            uplink.buf = std::mem::take(&mut self.pcm);
        }
    }
}

struct Admission {
    authorize: Arc<VoiceFrameAuthorizer<'static>>,
    accepted: oneshot::Sender<Result<bool, String>>,
    audio: Option<PendingAudio>,
}

enum WriteState {
    Waiting(Admission),
    Writing,
    Discarding,
}

struct GuardedWrite {
    remaining: usize,
    state: WriteState,
}

pub(super) struct EndpointIo<S> {
    stream: S,
    guarded: Option<GuardedWrite>,
}

impl<S> EndpointIo<S> {
    pub(super) fn new(stream: S) -> Self {
        Self { stream, guarded: None }
    }

    pub(super) fn abort_frame(&mut self) {
        self.guarded = None;
    }

    pub(super) fn guard_text_frame(
        &mut self,
        payload_bytes: usize,
        authorize: Arc<VoiceFrameAuthorizer<'static>>,
        accepted: oneshot::Sender<Result<bool, String>>,
        audio: Option<PendingAudio>,
    ) {
        // A Tungstenite client sends a text message in one masked frame. The preceding
        // frames have already been flushed. Limit the guard to this frame's byte range so
        // a pong appended while it waits still reaches the transport independently.
        let extended = match payload_bytes {
            0..=125 => 0,
            126..=65_535 => 2,
            _ => 8,
        };
        assert!(self.guarded.is_none());
        self.guarded = Some(GuardedWrite {
            remaining: payload_bytes + 2 + extended + 4,
            state: WriteState::Waiting(Admission { authorize, accepted, audio }),
        });
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for EndpointIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buffer)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for EndpointIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let Some(guarded) = this.guarded.as_mut() else {
            return Pin::new(&mut this.stream).poll_write(cx, bytes);
        };
        let prefix = &bytes[..bytes.len().min(guarded.remaining)];
        let outcome = match &guarded.state {
            WriteState::Waiting(admission) => {
                let mut attempt = None;
                let allowed = if admission.accepted.is_closed() {
                    Ok(false)
                } else {
                    (admission.authorize)(&mut || {
                        attempt = Some(Pin::new(&mut this.stream).poll_write(cx, prefix));
                        Ok(())
                    })
                };
                match attempt {
                    Some(Poll::Ready(Ok(written))) if written > 0 => {
                        if let WriteState::Waiting(mut admitted) =
                            std::mem::replace(&mut guarded.state, WriteState::Writing)
                        {
                            if let Some(audio) = admitted.audio.as_mut() {
                                audio.admit();
                            }
                            let _ = admitted.accepted.send(Ok(true));
                        }
                        Poll::Ready(Ok(written))
                    }
                    Some(attempt) => attempt,
                    None => {
                        if let WriteState::Waiting(rejected) =
                            std::mem::replace(&mut guarded.state, WriteState::Discarding)
                        {
                            let _ = rejected.accepted.send(allowed.map(|_| false));
                        }
                        Poll::Ready(Ok(prefix.len()))
                    }
                }
            }
            WriteState::Writing => Pin::new(&mut this.stream).poll_write(cx, prefix),
            WriteState::Discarding => Poll::Ready(Ok(prefix.len())),
        };
        match &outcome {
            Poll::Ready(Ok(handled)) => {
                guarded.remaining -= handled;
                if guarded.remaining == 0 {
                    this.guarded = None;
                }
            }
            Poll::Ready(Err(_)) => {
                this.guarded = None;
            }
            Poll::Pending => {}
        }
        outcome
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(2);

    fn permit(allowed: Arc<AtomicBool>) -> Arc<VoiceFrameAuthorizer<'static>> {
        Arc::new(move |write| {
            if !allowed.load(Ordering::Acquire) {
                return Ok(false);
            }
            write()?;
            Ok(true)
        })
    }

    #[tokio::test]
    async fn revocation_while_first_write_is_pending_discards_only_the_guarded_frame() {
        let (stream, mut peer) = duplex(1);
        let mut stream = EndpointIo::new(stream);
        stream.write_all(b"a").await.unwrap();
        let (sent, result) = oneshot::channel();
        let allowed = Arc::new(AtomicBool::new(true));
        stream.guard_text_frame(1, permit(allowed.clone()), sent, None);

        {
            // A one-byte text payload has a six-byte masked client header. The extra
            // byte represents unguarded traffic queued immediately after it.
            let mut pending = std::pin::pin!(stream.write_all(b"1234567b"));
            assert!(futures_util::poll!(&mut pending).is_pending());
            allowed.store(false, Ordering::Release);
            assert_eq!(peer.read_u8().await.unwrap(), b'a');
            timeout(WAIT, pending).await.unwrap().unwrap();
        }
        assert!(!timeout(WAIT, result).await.unwrap().unwrap().unwrap());
        assert_eq!(timeout(WAIT, peer.read_u8()).await.unwrap().unwrap(), b'b');
    }

    #[tokio::test]
    async fn revocation_after_first_byte_preserves_the_admitted_frame() {
        let (stream, mut peer) = duplex(1);
        let mut stream = EndpointIo::new(stream);
        let (sent, result) = oneshot::channel();
        let allowed = Arc::new(AtomicBool::new(true));
        stream.guard_text_frame(1, permit(allowed.clone()), sent, None);

        let mut pending = std::pin::pin!(stream.write_all(b"1234567"));
        assert!(futures_util::poll!(&mut pending).is_pending());
        assert!(timeout(WAIT, result).await.unwrap().unwrap().unwrap());
        allowed.store(false, Ordering::Release);
        let mut received = [0; 7];
        let (write, read) = tokio::join!(pending, peer.read_exact(&mut received));
        write.unwrap();
        read.unwrap();
        assert_eq!(&received, b"1234567");
    }

    #[tokio::test]
    async fn write_error_clears_guarded_state_and_restores_pending_audio() {
        let (stream, peer) = duplex(1);
        drop(peer);
        let mut stream = EndpointIo::new(stream);
        let uplink = Arc::new(Mutex::new(PcmUplinkBatcher::new(20)));
        let audio = PendingAudio::new(vec![1u8, 2, 3, 4], Arc::clone(&uplink));
        let (sent, _result) = oneshot::channel();
        let allowed = Arc::new(AtomicBool::new(true));
        stream.guard_text_frame(1, permit(allowed.clone()), sent, Some(audio));

        let err = stream.write_all(b"1234567").await;
        assert!(err.is_err(), "closed peer must return write error");
        assert!(
            stream.guarded.is_none(),
            "write error must clear guarded state so subsequent guard_text_frame never panics"
        );
        assert_eq!(
            uplink.lock().unwrap().flush(),
            Some(vec![1u8, 2, 3, 4]),
            "dropped PendingAudio must restore unsent PCM into uplink batcher"
        );
        let (sent2, _result2) = oneshot::channel();
        stream.guard_text_frame(1, permit(allowed), sent2, None);
    }
}
