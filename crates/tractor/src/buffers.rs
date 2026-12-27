//! The buffer size of a hub socket.
//!
//! The system default for a Unix socket is small (8 KiB on macOS), so a large frame crosses it in many
//! pieces, each one a wake-up for the other side. Every end of a hub connection (client, hub, provider)
//! widens its buffers; `just perf` measures the effect.

use std::os::fd::AsFd;

use socket2::SockRef;

/// Send and receive buffer asked for on each hub socket: one largest frame (`WIRE2`).
pub const SOCKET_BUFFER: usize = 1 << 20;

/// Ask for [`SOCKET_BUFFER`] in both directions. This only tunes: a system that refuses, or grants
/// less, leaves a connection that still works, so nothing is reported.
pub fn widen(socket: &impl AsFd) {
    let socket = SockRef::from(socket);
    let _ = socket.set_send_buffer_size(SOCKET_BUFFER);
    let _ = socket.set_recv_buffer_size(SOCKET_BUFFER);
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use super::*;

    #[test]
    fn a_widened_socket_holds_more_than_the_default() {
        let (stream, _peer) = UnixStream::pair().expect("pair");
        let socket = SockRef::from(&stream);
        let before = socket.send_buffer_size().expect("size");
        widen(&stream);
        let after = socket.send_buffer_size().expect("size");
        assert!(after > before, "{before} -> {after}");
    }
}
